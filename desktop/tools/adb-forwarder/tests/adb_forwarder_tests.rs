//! Deterministic integration and parity tests for `mpt-adb-forwarder` backend & service.
//! Zero live `adb`, `netsh`, `ssh`, network, UAC, or home-directory side effects.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mpt_adb_forwarder::broker::{
    BROKER_EXPECTED_ROOT_KEYS, BrokerExecutionOutcome, BrokerLaunch, BrokerLaunchError,
    BrokerLaunchResolver, BrokerLauncher, DisabledBrokerLauncher, approve_broker_request,
    hash_preconditions, is_valid_user_install_broker_under, sha256_file_hex,
    validate_broker_request_bytes,
};
use mpt_adb_forwarder::config::{
    DeviceConfiguration, ForwardDeviceConfig, ToolPaths, WifiDeviceConfig, cancel_broker_request,
    derive_portable_key_from, inspect_settings, list_broker_requests, load_workflow_state,
    parse_devices_ini, save_workflow_state, verify_broker_request_digest,
};
use mpt_adb_forwarder::encoding::sha256_hex;
use mpt_adb_forwarder::model::{
    AdbPortMapping, PortProxyPrecondition, create_apply_plan, create_revert_plan,
    parse_adb_devices_detailed, parse_adb_socket_rules, parse_portproxy_output,
};
use mpt_adb_forwarder::process::{
    BoxFuture, Clock, LongRunningRequest, LongRunningResult, OwnedProcess, ProcessRequest,
    ProcessResult, ProcessRunner, ProcessStopResult, TcpProber,
};
use mpt_adb_forwarder::redact::{display_device_id, display_text, redact_adb_devices, redact_adb_version, redact_secrets};
use mpt_adb_forwarder::service::{
    LogRotationPolicy, RuntimeHooks, install_hooks, remove_runtime, runtime_for,
};
use mpt_adb_forwarder::time_util::{format_unix_ms, parse_rfc3339_ms};
use mpt_adb_forwarder::workflow::{
    AdbForwardRequest, BrokerRuntime, CleanupState, ConnectionMode, WorkflowEnv,
    cleanup_forward_with_broker, run_forward_with_broker,
};
use mpt_adb_forwarder::{execute, execute_with_cancel, run};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mpt_adb_fwd_test_{tag}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        remove_runtime(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct MockClock {
    wall_ms: AtomicI64,
    mono_ms: AtomicU64,
    sleep_notify: Notify,
    auto_advance: bool,
}

impl MockClock {
    fn new(wall_ms: i64) -> Self {
        Self {
            wall_ms: AtomicI64::new(wall_ms),
            mono_ms: AtomicU64::new(1_000),
            sleep_notify: Notify::new(),
            auto_advance: false,
        }
    }

    fn advance_ms(&self, delta: u64) {
        self.wall_ms.fetch_add(delta as i64, Ordering::SeqCst);
        self.mono_ms.fetch_add(delta, Ordering::SeqCst);
        self.sleep_notify.notify_waiters();
    }
}

impl Clock for MockClock {
    fn now_unix_ms(&self) -> i64 {
        self.wall_ms.load(Ordering::SeqCst)
    }

    fn monotonic_ms(&self) -> u64 {
        self.mono_ms.load(Ordering::SeqCst)
    }

    fn sleep<'a>(
        &'a self,
        duration: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.auto_advance{self.advance_ms(duration.as_millis() as u64);return !cancel.is_cancelled();}
            tokio::select! {
                _ = cancel.cancelled() => false,
                _ = self.sleep_notify.notified() => true,
            }
        })
    }
}

type RunnerHandler = Arc<dyn Fn(&ProcessRequest) -> ProcessResult + Send + Sync>;

struct MockRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    handler: Mutex<RunnerHandler>,
    identities: Mutex<HashMap<u32, OwnedProcess>>,
    started_tunnels: Mutex<VecDeque<LongRunningResult>>,
    stopped_pids: Mutex<Vec<u32>>,
}

impl MockRunner {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&ProcessRequest) -> ProcessResult + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Mutex::new(Arc::new(f)),
            identities: Mutex::new(HashMap::new()),
            started_tunnels: Mutex::new(VecDeque::new()),
            stopped_pids: Mutex::new(Vec::new()),
        }
    }

    fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }

    fn count_calls_matching(&self, subcmd: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, args)| args.iter().any(|a| a == subcmd))
            .count()
    }
}

impl ProcessRunner for MockRunner {
    fn run<'a>(
        &'a self,
        request: ProcessRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessResult> {
        self.calls
            .lock()
            .unwrap()
            .push((request.program.clone(), request.args.clone()));
        let handler = self.handler.lock().unwrap().clone();
        let res = handler(&request);
        Box::pin(async move { res })
    }

    fn start_long_running<'a>(
        &'a self,
        request: LongRunningRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, LongRunningResult> {
        self.calls
            .lock()
            .unwrap()
            .push((request.program, request.args));
        let next = self
            .started_tunnels
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(LongRunningResult {
                started: true,
                process_id: 4242,
                error: String::new(),
                ownership: Some(OwnedProcess {
                    process_id: 4242,
                    start_time_unix_ms: 99_999,
                    executable_path: "ssh".to_string(),
                    ownership_token: "tok-4242".to_string(),
                }),
            });
        Box::pin(async move { next })
    }

    fn get_process_identity<'a>(
        &'a self,
        pid: u32,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Option<OwnedProcess>> {
        let found = self.identities.lock().unwrap().get(&pid).cloned();
        Box::pin(async move { found })
    }

    fn find_process_ids<'a>(
        &'a self,
        _process_name: String,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Vec<u32>> {
        Box::pin(async { Vec::new() })
    }

    fn stop_processes<'a>(
        &'a self,
        pids: Vec<u32>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, ProcessStopResult> {
        self.stopped_pids.lock().unwrap().extend(&pids);
        Box::pin(async move {
            ProcessStopResult {
                stopped_process_ids: pids,
                remaining_process_ids: Vec::new(),
            }
        })
    }
}

struct MockTcp {
    reachable: Mutex<HashMap<(String, u16), bool>>,
}

impl MockTcp {
    fn new(entries: &[(&str, u16, bool)]) -> Self {
        let mut map = HashMap::new();
        for &(h, p, ok) in entries {
            map.insert((h.to_string(), p), ok);
        }
        Self {
            reachable: Mutex::new(map),
        }
    }

    fn set(&self, host: &str, port: u16, ok: bool) {
        self.reachable
            .lock()
            .unwrap()
            .insert((host.to_string(), port), ok);
    }
}

impl TcpProber for MockTcp {
    fn can_connect<'a>(
        &'a self,
        host: String,
        port: u16,
        _timeout: Duration,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, bool> {
        let ok = self
            .reachable
            .lock()
            .unwrap()
            .get(&(host, port))
            .copied()
            .unwrap_or(false);
        Box::pin(async move { ok })
    }
}

fn make_fake_broker(root: &std::path::Path, bytes: &[u8]) -> BrokerLaunch {
    let dir = root.join("fake-broker-install").join("Broker");
    fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("mpt-broker.exe");
    fs::write(&exe, bytes).unwrap();
    let sha256 = sha256_file_hex(&exe).unwrap();
    BrokerLaunch {
        executable_path: exe,
        sha256,
    }
}

struct FixedBrokerResolver {
    result: Mutex<Result<BrokerLaunch, String>>,
}

impl FixedBrokerResolver {
    fn available(launch: BrokerLaunch) -> Self {
        Self {
            result: Mutex::new(Ok(launch)),
        }
    }

    fn unavailable(msg: &str) -> Self {
        Self {
            result: Mutex::new(Err(msg.to_string())),
        }
    }

    fn set(&self, next: Result<BrokerLaunch, String>) {
        *self.result.lock().unwrap() = next;
    }
}

impl BrokerLaunchResolver for FixedBrokerResolver {
    fn resolve(&self) -> Result<BrokerLaunch, String> {
        self.result.lock().unwrap().clone()
    }
}

type BrokerLauncherHandler =
    Arc<dyn Fn(&BrokerLaunch, &[String]) -> Result<i32, BrokerLaunchError> + Send + Sync>;

struct FakeBrokerLauncher {
    calls: Mutex<Vec<(BrokerLaunch, Vec<String>)>>,
    handler: Mutex<BrokerLauncherHandler>,
}

impl FakeBrokerLauncher {
    fn new<F>(f: F) -> Self
    where
        F: Fn(&BrokerLaunch, &[String]) -> Result<i32, BrokerLaunchError> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Mutex::new(Arc::new(f)),
        }
    }

    fn set_handler<F>(&self, f: F)
    where
        F: Fn(&BrokerLaunch, &[String]) -> Result<i32, BrokerLaunchError> + Send + Sync + 'static,
    {
        *self.handler.lock().unwrap() = Arc::new(f);
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn calls(&self) -> Vec<(BrokerLaunch, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl BrokerLauncher for FakeBrokerLauncher {
    fn is_enabled(&self) -> bool {
        true
    }

    fn launch<'a>(
        &'a self,
        launch: &'a BrokerLaunch,
        args: &'a [String],
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<i32, BrokerLaunchError>> {
        self.calls
            .lock()
            .unwrap()
            .push((launch.clone(), args.to_vec()));
        let handler = self.handler.lock().unwrap().clone();
        let res = handler(launch, args);
        Box::pin(async move { res })
    }
}

fn ok_res(tool: &str, stdout: &str) -> ProcessResult {
    ProcessResult {
        tool: tool.to_string(),
        available: true,
        started: true,
        exit_code: 0,
        stdout: stdout.to_string(),
        stderr: String::new(),
        timed_out: false,
        duration_ms: 5,
    }
}

const SAMPLE_NETSH: &str = "\
Listen on ipv4:             Connect to ipv4:\n\
\n\
Address         Port        Address         Port\n\
--------------- ----------  --------------- ----------\n\
0.0.0.0         15555       127.0.0.1       30555\n\
0.0.0.0         15557       127.0.0.1       15556\n";

const SAMPLE_ADB_DEVICES: &str = "\
List of devices attached\n\
USB12345               device product:raven model:Pixel_6_Pro transport_id:1\n\
USB99999               unauthorized usb:1-2 transport_id:2\n\
10.33.0.243:5555       device product:panther model:Pixel_7 transport_id:3\n";

#[test]
fn parsers_and_planner_match_legacy_parity() {
    let rules = parse_portproxy_output(SAMPLE_NETSH);
    assert_eq!(rules.len(), 2);
    assert_eq!(rules[0].listen_port, 15555);
    assert_eq!(rules[0].connect_port, 30555);

    let desired = vec![
        AdbPortMapping {
            id: "r1".into(),
            name: "unchanged".into(),
            enabled: true,
            listen_address: "0.0.0.0".into(),
            listen_port: 15555,
            connect_address: "127.0.0.1".into(),
            connect_port: 30555,
        },
        AdbPortMapping {
            id: "r2".into(),
            name: "changed".into(),
            enabled: true,
            listen_address: "0.0.0.0".into(),
            listen_port: 15557,
            connect_address: "127.0.0.1".into(),
            connect_port: 30557,
        },
        AdbPortMapping {
            id: "r3".into(),
            name: "new".into(),
            enabled: true,
            listen_address: "0.0.0.0".into(),
            listen_port: 15560,
            connect_address: "127.0.0.1".into(),
            connect_port: 30560,
        },
    ];
    let plan = create_apply_plan(&desired, &rules, &[]);
    assert!(plan.has_changes);
    assert_eq!(plan.to_apply.len(), 2);
    assert_eq!(plan.to_remove.len(), 1);
    assert_eq!(plan.rollback.len(), 2);
    assert_eq!(plan.rollback[0].operation, "apply");
    assert_eq!(plan.rollback[0].rule.connect_port, 15556);
    assert_eq!(plan.rollback[1].operation, "remove");
    assert_eq!(plan.rollback[1].rule.listen_port, 15560);

    let revert = create_revert_plan(&desired, &rules, &[]);
    assert_eq!(revert.to_apply.len(), 0);
    assert_eq!(revert.to_remove.len(), 2);
    assert_eq!(revert.rollback.len(), 2);
    assert!(revert.rollback.iter().all(|s| s.operation == "apply"));

    let pre1 = PortProxyPrecondition::capture(&[rules[1].clone(), rules[0].clone()], &rules);
    let pre2 = PortProxyPrecondition::capture(&[rules[0].clone(), rules[1].clone()], &rules);
    assert_eq!(
        PortProxyPrecondition::hash_all(&pre1),
        PortProxyPrecondition::hash_all(&pre2)
    );

    let devices = parse_adb_devices_detailed(SAMPLE_ADB_DEVICES);
    assert_eq!(devices.len(), 3);
    assert!(devices[0].authorized);
    assert_eq!(devices[0].connection_type, "usb");
    assert_eq!(devices[0].model, "Pixel 6 Pro");
    assert!(!devices[1].authorized);
    assert_eq!(devices[1].state, "unauthorized");
    assert!(devices[2].authorized);
    assert_eq!(devices[2].connection_type, "wireless");

    let fwds = parse_adb_socket_rules("USB12345 tcp:15556 tcp:5555\n", None);
    assert_eq!(fwds.len(), 1);
    assert_eq!(fwds[0].local, "tcp:15556");
    let revs = parse_adb_socket_rules("tcp:8080 tcp:8081\n", Some("USB12345"));
    assert_eq!(revs.len(), 1);
    assert_eq!(revs[0].serial, "USB12345");
}

#[test]
fn redaction_and_rfc3339_round_trip() {
    let secret = redact_secrets(r#"{"apiKey":"abc123","password":"pw"} token=xyz999 mpt://pair/secret123"#);
    assert!(!secret.contains("abc123"));
    assert!(!secret.contains("pw"));
    assert!(!secret.contains("xyz999"));
    assert!(!secret.contains("secret123"));
    assert!(secret.contains("mpt://connection/****"));

    let ver = redact_adb_version("Android Debug Bridge version 1.0.41\nInstalled as /Users/dev/adb\n");
    assert!(ver.contains("Installed as <adb-path>"));
    assert!(!ver.contains("/Users/dev/adb"));

    let devs = redact_adb_devices(SAMPLE_ADB_DEVICES);
    assert!(!devs.contains("USB12345"));
    assert!(devs.contains("<adb-device-1>"));
    assert!(devs.contains("<adb-device-2>"));

    let masked = display_text(
        "USB12345 bridged 0.0.0.0:15557 -> 127.0.0.1:15556",
        Some("USB12345"),
    );
    assert!(masked.contains(&display_device_id("USB12345")));
    assert!(masked.contains("共享端口 15557"));
    assert!(masked.contains("内部连接"));

    let ts = 1_798_257_348_123i64;
    let formatted = format_unix_ms(ts);
    assert_eq!(parse_rfc3339_ms(&formatted), Some(ts));
}

#[test]
fn workflow_state_aes_gcm_round_trip_and_plaintext_migration() {
    let tmp = TempRoot::new("wfstate");
    let paths = ToolPaths::from_root(&tmp.path);
    let key = derive_portable_key_from("alice", "devbox", "/home/alice");

    // Seed legacy plaintext format
    fs::create_dir_all(paths.workflow_state_path.parent().unwrap()).unwrap();
    let legacy = json!({
        "request": { "deviceSerial": "USB12345", "localForwardPort": 15556, "sharedPort": 15557, "devicePort": 5555 },
        "cleanup": { "adbForwardOwned": true },
        "approvalRequired": false,
        "updatedAt": "2026-12-26T00:00:00.000Z"
    });
    fs::write(&paths.workflow_state_path, serde_json::to_string(&legacy).unwrap()).unwrap();

    let loaded = load_workflow_state(&paths.workflow_state_path, Some(&key)).expect("migrated");
    assert_eq!(loaded.request["deviceSerial"], "USB12345");

    // Verify file was migrated to schemaVersion 2 encrypted envelope
    let raw = fs::read_to_string(&paths.workflow_state_path).unwrap();
    let env: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(env["schemaVersion"], 2);
    assert_eq!(env["protection"], "user-bound-aes-gcm");
    assert!(!raw.contains("USB12345"));

    // Wrong key cannot decrypt
    let wrong_key = derive_portable_key_from("bob", "devbox", "/home/bob");
    assert!(load_workflow_state(&paths.workflow_state_path, Some(&wrong_key)).is_none());

    // Explicit save + reload round-trip
    save_workflow_state(&paths.workflow_state_path, &loaded, Some(&key)).unwrap();
    let reloaded = load_workflow_state(&paths.workflow_state_path, Some(&key)).unwrap();
    assert_eq!(reloaded.cleanup["adbForwardOwned"], true);
}

#[tokio::test]
async fn idle_service_does_not_poll_or_spawn_adb() {
    let tmp = TempRoot::new("idle");
    let runner = Arc::new(MockRunner::new(|req| ok_res(&req.program, SAMPLE_ADB_DEVICES)));
    let clock = Arc::new(MockClock::new(1_798_257_000_000));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: clock.clone(),
            is_windows: true,
            is_macos: false,
            interval: Duration::from_secs(1),
            ..Default::default()
        },
    );

    let cancel = CancellationToken::new();
    let task_root = tmp.path.clone();
    let task_cancel = cancel.clone();
    let handle = tokio::spawn(async move {
        run(task_root, "adb-forwarder.service".to_string(), task_cancel).await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    clock.advance_ms(60_000);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let state = execute(&tmp.path, "serviceState", json!({})).await.unwrap();
    assert_eq!(state["data"]["health"], "idle");
    assert_eq!(runner.recorded_calls().len(), 0);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("service exited promptly")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn rejects_unknown_service_unit() {
    let tmp = TempRoot::new("badunit");
    let err = run(tmp.path.clone(), "wrong.service".to_string(), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("adb-forwarder.service"));
}

#[tokio::test]
async fn portproxy_apply_and_revert_create_broker_requests_without_elevation() {
    let tmp = TempRoot::new("broker");
    let runner = Arc::new(MockRunner::new(|req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, SAMPLE_NETSH)
        } else {
            ok_res(&req.program, "")
        }
    }));
    let clock = Arc::new(MockClock::new(1_798_257_000_000));
    let fake_broker = make_fake_broker(&tmp.path, b"MZ-fake-mpt-broker");
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: clock.clone(),
            broker_launch_resolver: Arc::new(FixedBrokerResolver::available(fake_broker.clone())),
            is_windows: true,
            is_macos: false,
            ..Default::default()
        },
    );

    let mappings = json!([
        {
            "id": "m1",
            "name": "Dev Phone",
            "enabled": true,
            "listenAddress": "0.0.0.0",
            "listenPort": 15560,
            "connectAddress": "127.0.0.1",
            "connectPort": 30560
        }
    ]);

    // Plan succeeds read-only
    let plan_res = execute(
        &tmp.path,
        "adb-forwarder.portproxy.plan",
        json!({ "mappings": mappings }),
    )
    .await
    .unwrap();
    assert_eq!(plan_res["state"], "succeeded");
    assert_eq!(plan_res["data"]["plan"]["hasChanges"], true);

    // Apply MUST return permission-required and NEVER call mutating netsh
    let apply_res = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": mappings, "reason": "Add dev mapping" }),
    )
    .await
    .unwrap();
    assert_eq!(apply_res["ok"], false);
    assert_eq!(apply_res["state"], "permission-required");
    assert_eq!(apply_res["error"]["code"], "MPT_PERMISSION_REQUIRED");
    let details = &apply_res["error"]["details"];
    assert_eq!(details["actionId"], "network.portproxy.apply");
    assert_eq!(details["broker"], "mpt-broker");
    assert_eq!(details["brokerSha256"], fake_broker.sha256);
    let req_file = PathBuf::from(details["requestFile"].as_str().unwrap());
    let digest = details["requestDigest"].as_str().unwrap();
    let token = details["requestToken"].as_str().unwrap();
    assert!(req_file.is_file());
    assert!(verify_broker_request_digest(&req_file, digest).unwrap());
    let broker_args: Vec<String> = details["brokerArgs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(broker_args[0], "portproxy");
    assert_eq!(broker_args[1], "execute-request");
    assert_eq!(broker_args[2], "--request-file");
    assert_eq!(broker_args[4], "--token");
    assert_eq!(broker_args[5], token);
    assert_eq!(broker_args[6], "--digest");
    assert_eq!(broker_args[7], digest);
    assert_eq!(broker_args[8], "--broker-sha256");
    assert_eq!(broker_args[9], fake_broker.sha256);

    // Confirm raw request JSON has EXACTLY the 10 keys required by mpt-broker (no stray keys)
    let raw_bytes = fs::read(&req_file).unwrap();
    let raw_json: Value = serde_json::from_slice(&raw_bytes).unwrap();
    let root_obj = raw_json.as_object().unwrap();
    assert_eq!(root_obj.len(), BROKER_EXPECTED_ROOT_KEYS.len());
    for key in BROKER_EXPECTED_ROOT_KEYS {
        assert!(root_obj.contains_key(*key), "missing broker key: {key}");
    }
    assert_eq!(raw_json["broker"].as_object().unwrap().len(), 2);
    assert!(validate_broker_request_bytes(&raw_bytes, token, clock.now_unix_ms(), true).is_ok());

    // Confirm broker-requests/ directory contains only <token>.json
    let req_dir_entries: Vec<_> = fs::read_dir(ToolPaths::from_root(&tmp.path).broker_requests_dir)
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(req_dir_entries.len(), 1);

    // Confirm ZERO mutating netsh commands were executed
    for (prog, args) in runner.recorded_calls() {
        if prog.to_ascii_lowercase().contains("netsh") {
            assert!(args.iter().any(|a| a == "show"), "unexpected netsh call: {args:?}");
        }
    }

    // List and cancel request
    let paths = ToolPaths::from_root(&tmp.path);
    assert_eq!(list_broker_requests(&paths, clock.now_unix_ms()).len(), 1);
    assert!(cancel_broker_request(&paths, token).unwrap());
    assert_eq!(list_broker_requests(&paths, clock.now_unix_ms()).len(), 0);

    // Invalid mapping returns MPT_VALIDATION_FAILED
    let invalid = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": [{ "listenAddress": "0.0.0.0", "listenPort": 0, "connectAddress": "127.0.0.1", "connectPort": 5555 }] }),
    )
    .await
    .unwrap();
    assert_eq!(invalid["error"]["code"], "MPT_VALIDATION_FAILED");

    // Revert creates network.portproxy.remove request
    let revert_res = execute(
        &tmp.path,
        "adb-forwarder.portproxy.revert",
        json!({
            "mappings": [{
                "id": "existing",
                "name": "Existing",
                "enabled": true,
                "listenAddress": "0.0.0.0",
                "listenPort": 15555,
                "connectAddress": "127.0.0.1",
                "connectPort": 30555
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(revert_res["state"], "permission-required");
    assert_eq!(revert_res["error"]["details"]["actionId"], "network.portproxy.remove");
}

#[tokio::test]
async fn settings_revision_conflict_and_config_save() {
    let tmp = TempRoot::new("settings");
    let first = execute(&tmp.path, "getSettings", json!({})).await.unwrap();
    assert_eq!(first["revision"], 1);

    let updated = execute(
        &tmp.path,
        "updateSettings",
        json!({
            "expectedRevision": 1,
            "patch": { "adbPath": "/opt/homebrew/bin/adb" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(updated["revision"], 2);
    assert_eq!(updated["values"]["adbPath"], "/opt/homebrew/bin/adb");

    // Stale revision fails with MPT_SETTINGS_CONFLICT
    let err = execute(
        &tmp.path,
        "updateSettings",
        json!({
            "expectedRevision": 1,
            "patch": { "adbPath": "adb" }
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("MPT_SETTINGS_CONFLICT"));

    // Reject non-brokered applyMode
    let mode_err = execute(
        &tmp.path,
        "updateSettings",
        json!({
            "expectedRevision": 2,
            "patch": { "applyMode": "direct" }
        }),
    )
    .await
    .unwrap_err();
    assert!(mode_err.to_string().contains("MPT_VALIDATION_FAILED"));

    // Save devices.ini atomically
    let saved = execute(
        &tmp.path,
        "adb-forwarder.config.save",
        json!({
            "expectedRevision": 2,
            "adbPath": "/usr/local/bin/adb",
            "config": {
                "forwardDevices": [{ "deviceId": "USB12345", "port": 15555 }],
                "wakeupPadDeviceId": "PAD001",
                "wifiDevices": [{
                    "name": "Pixel7",
                    "enabled": true,
                    "usbSerial": "USB12345",
                    "host": "10.33.0.243",
                    "port": 5555,
                    "intervalSeconds": 60
                }]
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(saved["revision"], 3);
    assert_eq!(saved["config"]["forwardDevices"][0]["deviceId"], "USB12345");
    assert_eq!(saved["config"]["wifiDevices"][0]["name"], "Pixel7");

    // Duplicate port rejected
    let dup_err = execute(
        &tmp.path,
        "adb-forwarder.config.save",
        json!({
            "config": {
                "forwardDevices": [
                    { "deviceId": "A", "port": 15555 },
                    { "deviceId": "B", "port": 15555 }
                ],
                "wakeupPadDeviceId": "",
                "wifiDevices": []
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(dup_err.to_string().contains("重复"));
}

#[tokio::test]
async fn usb_events_wifi_cooldown_and_wakeup_throttle() {
    let tmp = TempRoot::new("events");
    let paths = ToolPaths::from_root(&tmp.path);
    DeviceConfiguration {
        forward_devices: vec![ForwardDeviceConfig {
            device_id: "USB12345".into(),
            port: 15555,
        }],
        wakeup_pad_device_id: "PAD001".into(),
        wifi_devices: vec![WifiDeviceConfig {
            name: "Pixel7".into(),
            enabled: true,
            usb_serial: "USB12345".into(),
            host: "10.33.0.243".into(),
            port: 5555,
            interval_seconds: 60,
        }],
    }
    .save_to_path(&paths.config_path)
    .unwrap();

    let devices_text = Arc::new(Mutex::new(
        "List of devices attached\nUSB12345 unauthorized\nPAD001 device\n".to_string(),
    ));
    let dt_clone = devices_text.clone();
    let runner = Arc::new(MockRunner::new(move |req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, SAMPLE_NETSH)
        } else if req.args.iter().any(|a| a == "devices") {
            ok_res(&req.program, &dt_clone.lock().unwrap())
        } else if req.args.iter().any(|a| a == "connect") {
            ok_res(&req.program, "connected to 10.33.0.243:5555")
        } else {
            ok_res(&req.program, "")
        }
    }));
    let tcp = Arc::new(MockTcp::new(&[("10.33.0.243", 5555, true)]));
    let clock = Arc::new(MockClock::new(1_798_257_000_000));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: tcp.clone(),
            clock: clock.clone(),
            is_windows: true,
            is_macos: false,
            interval: Duration::from_secs(5),
            ..Default::default()
        },
    );

    let rt = mpt_adb_forwarder::service::runtime_for(&tmp.path);
    // Refresh 1: USB12345 unauthorized, PAD001 wakes once, Wi-Fi connects
    let s1 = rt.refresh_once(false, &CancellationToken::new()).await.unwrap();
    assert_eq!(s1.forward_devices[0].status, "unauthorized");
    assert!(!s1.forward_devices[0].authorized);
    assert_eq!(s1.wifi_devices[0].status, "reachable");
    assert_eq!(runner.count_calls_matching("keyevent"), 1);
    assert_eq!(runner.count_calls_matching("connect"), 1);

    // Refresh 2 (10s later, same device states): Wi-Fi cached, WakeupPad throttled (<30s)
    clock.advance_ms(10_000);
    *devices_text.lock().unwrap() =
        "List of devices attached\nUSB12345 device\nPAD001 device\n".to_string();
    let s2 = rt.refresh_once(false, &CancellationToken::new()).await.unwrap();
    assert_eq!(s2.forward_devices[0].status, "online");
    assert!(s2.forward_devices[0].authorized);
    assert!(s2.forward_devices[0].adb_forward_ready);
    assert_eq!(runner.count_calls_matching("keyevent"), 1);

    // Check USB authorization transition event emitted
    let ev_res = execute(&tmp.path, "adb-forwarder.events.poll", json!({ "sinceSeq": 0 }))
        .await
        .unwrap();
    let events = ev_res["events"].as_array().unwrap();
    assert!(events.iter().any(|e| e["eventType"] == "device.authorized"));

    // Refresh 3 (25s later -> total 35s >= 30s): WakeupPad fires again; Wi-Fi triggers tcpip when unreachable
    clock.advance_ms(25_000);
    tcp.set("10.33.0.243", 5555, false);
    let s3 = rt.refresh_once(true, &CancellationToken::new()).await.unwrap();
    assert_eq!(runner.count_calls_matching("keyevent"), 2);
    assert_eq!(s3.wifi_devices[0].status, "recovering");
    assert_eq!(runner.count_calls_matching("tcpip"), 1);
}

#[tokio::test]
async fn macos_platform_disables_portproxy_and_keeps_adb_commands_working() {
    let tmp = TempRoot::new("macos");
    let runner = Arc::new(MockRunner::new(|req| {
        if req.args.iter().any(|a| a == "version") {
            ok_res(&req.program, "Android Debug Bridge version 1.0.41\nInstalled as /opt/homebrew/bin/adb")
        } else if req.args.iter().any(|a| a == "devices") {
            ok_res(&req.program, SAMPLE_ADB_DEVICES)
        } else if req.args.iter().any(|a| a == "forward") && req.args.iter().any(|a| a == "--list") {
            ok_res(&req.program, "USB12345 tcp:15556 tcp:5555\n")
        } else if req.args.iter().any(|a| a == "reverse") && req.args.iter().any(|a| a == "--list") {
            ok_res(&req.program, "USB12345 tcp:8080 tcp:8080\n")
        } else {
            ok_res(&req.program, "")
        }
    }));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: Arc::new(MockClock::new(1_798_257_000_000)),
            is_windows: false,
            is_macos: true,
            ..Default::default()
        },
    );

    let diag = execute(&tmp.path, "adb-forwarder.diagnostics.summary", json!({}))
        .await
        .unwrap();
    assert_eq!(diag["data"]["platform"], "macos");
    assert_eq!(diag["data"]["portproxy"]["available"], false);
    assert_eq!(diag["data"]["forwards"].as_array().unwrap().len(), 1);
    assert_eq!(diag["data"]["reverses"].as_array().unwrap().len(), 1);
    assert!(diag["data"]["adbVersion"]["stdout"].as_str().unwrap().contains("<adb-path>"));

    // Add and remove forward/reverse rules on macOS
    let add_fwd = execute(
        &tmp.path,
        "adb-forwarder.forward.add",
        json!({ "serial": "USB12345", "local": "tcp:15556", "remote": "tcp:5555" }),
    )
    .await
    .unwrap();
    assert_eq!(add_fwd["ok"], true);
    let add_rev = execute(
        &tmp.path,
        "adb-forwarder.reverse.add",
        json!({ "serial": "USB12345", "remote": "tcp:8080", "local": "tcp:8080" }),
    )
    .await
    .unwrap();
    assert_eq!(add_rev["ok"], true);

    // Reject invalid socket spec
    let bad = execute(
        &tmp.path,
        "adb-forwarder.forward.add",
        json!({ "local": "tcp:0", "remote": "tcp:5555" }),
    )
    .await;
    assert!(bad.is_err());

    // Ensure netsh was never invoked on macOS
    assert!(runner
        .recorded_calls()
        .iter()
        .all(|(p, _)| !p.to_ascii_lowercase().contains("netsh")));
}

#[tokio::test]
async fn workflow_missing_portproxy_requests_broker_and_cleanup_verifies_pid_ownership() {
    let tmp = TempRoot::new("workflow");
    let key = derive_portable_key_from("tester", "host", "/tmp/tester");
    let runner = Arc::new(MockRunner::new(|req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, "") // No portproxy rules yet
        } else if req.args.iter().any(|a| a == "version") {
            ok_res(&req.program, "Android Debug Bridge version 1.0.41")
        } else if req.args.iter().any(|a| a == "devices") {
            ok_res(&req.program, "List of devices attached\nUSB12345 device model:Test\n")
        } else if req.args.iter().any(|a| a == "getprop") {
            ok_res(&req.program, "5555")
        } else {
            ok_res(&req.program, "")
        }
    }));
    let fake_broker = make_fake_broker(&tmp.path, b"MZ-fake-workflow-broker");
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: Arc::new(MockClock::new(1_798_257_000_000)),
            broker_launch_resolver: Arc::new(FixedBrokerResolver::available(fake_broker)),
            is_windows: true,
            is_macos: false,
            workflow_state_key: Some(key),
            ..Default::default()
        },
    );

    let req_json = json!({
        "deviceSerial": "USB12345",
        "localForwardPort": 15556,
        "sharedPort": 15557,
        "devicePort": 5555,
        "includeSsh": false,
        "connectionMode": "wired"
    });

    // Missing portproxy emits broker approval request instead of direct elevated netsh
    let start_res = execute(
        &tmp.path,
        "adb-forwarder.workflow.start",
        json!({ "request": req_json }),
    )
    .await
    .unwrap();
    assert_eq!(start_res["workflow"]["approvalRequired"], true);
    assert_eq!(start_res["pendingBrokerRequests"].as_array().unwrap().len(), 1);
    assert!(start_res["workflow"]["brokerRequest"]["token"].as_str().unwrap().len() == 32);

    // Cleanup with mismatched PID start time MUST NOT stop unrelated process
    runner.identities.lock().unwrap().insert(
        7777,
        OwnedProcess {
            process_id: 7777,
            start_time_unix_ms: 111, // mismatched
            executable_path: "ssh".to_string(),
            ownership_token: String::new(),
        },
    );
    let cleanup_res = execute(
        &tmp.path,
        "adb-forwarder.workflow.cleanup",
        json!({
            "request": req_json,
            "cleanupState": {
                "tunnelStarted": true,
                "tunnelProcessIds": [7777],
                "tunnelOwnership": [{
                    "processId": 7777,
                    "startTimeUnixMs": 999,
                    "executablePath": "ssh",
                    "ownershipToken": "mine"
                }],
                "adbForwardOwned": true,
                "deviceTcpChanged": true,
                "originalDeviceTcpPort": ""
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(cleanup_res["workflow"]["success"], true);
    assert!(runner.stopped_pids.lock().unwrap().is_empty());

    // Now simulate matching ownership + owned portproxy -> stops PID and creates Remove broker request
    runner.identities.lock().unwrap().insert(
        8888,
        OwnedProcess {
            process_id: 8888,
            start_time_unix_ms: 555,
            executable_path: "ssh".to_string(),
            ownership_token: String::new(),
        },
    );
    let cleanup_owned = execute(
        &tmp.path,
        "adb-forwarder.workflow.cleanup",
        json!({
            "request": req_json,
            "cleanupState": {
                "tunnelStarted": true,
                "tunnelProcessIds": [8888],
                "tunnelOwnership": [{
                    "processId": 8888,
                    "startTimeUnixMs": 555,
                    "executablePath": "ssh",
                    "ownershipToken": "mine"
                }],
                "portProxyOwned": true
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(*runner.stopped_pids.lock().unwrap(), vec![8888]);
    assert_eq!(cleanup_owned["workflow"]["approvalRequired"], true);
    assert_eq!(
        cleanup_owned["workflow"]["brokerRequest"]["action"],
        "Remove"
    );

    // Cancel workflow when idle returns canceled=false cleanly
    let cancel_res = execute(&tmp.path, "adb-forwarder.workflow.cancel", json!({}))
        .await
        .unwrap();
    assert_eq!(cancel_res["canceled"], false);

    // Confirm unknown command fails with MPT_NOT_FOUND
    let unknown = execute(&tmp.path, "adb-forwarder.does.not.exist", json!({}))
        .await
        .unwrap_err();
    assert!(unknown.to_string().contains("MPT_NOT_FOUND"));
}

#[tokio::test]
async fn broker_wire_contract_limits_conflicts_and_fail_closed_availability() {
    // Verify canonical pre-state SHA-256 matches desktop/apps/broker/src/portproxy.rs
    let p_v6 = PortProxyPrecondition {
        listen_address: "0:0:0:0:0:0:0:1".into(),
        listen_port: 15557,
        exists: true,
        connect_address: "0:0:0:0:0:0:0:1".into(),
        connect_port: 15556,
    };
    let p_miss = PortProxyPrecondition {
        listen_address: "0.0.0.0".into(),
        listen_port: 15555,
        exists: false,
        connect_address: "ignored".into(),
        connect_port: 9999,
    };
    let expected_canonical = "0.0.0.0|15555|0||0\n::1|15557|1|::1|15556\n";
    assert_eq!(
        hash_preconditions(&[p_v6, p_miss]),
        sha256_hex(expected_canonical.as_bytes())
    );

    let tmp = TempRoot::new("broker_contract");
    let runner = Arc::new(MockRunner::new(|req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, SAMPLE_NETSH)
        } else {
            ok_res(&req.program, "")
        }
    }));
    let clock = Arc::new(MockClock::new(1_798_257_000_000));
    let resolver = Arc::new(FixedBrokerResolver::unavailable("broker missing"));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: clock.clone(),
            broker_launch_resolver: resolver.clone(),
            is_windows: true,
            is_macos: false,
            ..Default::default()
        },
    );

    let new_mapping = json!([{
        "id": "m1",
        "name": "New",
        "enabled": true,
        "listenAddress": "0.0.0.0",
        "listenPort": 15560,
        "connectAddress": "127.0.0.1",
        "connectPort": 30560
    }]);

    // Missing broker fails closed with MPT_RUNTIME_UNAVAILABLE and writes zero files
    let unavail = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": new_mapping }),
    )
    .await
    .unwrap();
    assert_eq!(unavail["error"]["code"], "MPT_RUNTIME_UNAVAILABLE");
    assert!(list_broker_requests(&ToolPaths::from_root(&tmp.path), clock.now_unix_ms()).is_empty());

    // Now install fake broker
    let broker = make_fake_broker(&tmp.path, b"MZ-contract-broker");
    resolver.set(Ok(broker.clone()));

    // Check broker availability command (SystemBrokerLauncher enabled on Windows by default)
    let avail = execute(&tmp.path, "adb-forwarder.broker.availability", json!({}))
        .await
        .unwrap();
    assert_eq!(avail["brokerAvailable"], true);
    assert_eq!(avail["directElevationEnabled"], cfg!(windows));

    // No-op apply (rule already matches SAMPLE_NETSH) creates zero broker requests
    let noop = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({
            "mappings": [{
                "id": "same",
                "name": "Same",
                "enabled": true,
                "listenAddress": "0.0.0.0",
                "listenPort": 15555,
                "connectAddress": "127.0.0.1",
                "connectPort": 30555
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(noop["ok"], true);
    assert_eq!(noop["data"]["noop"], true);
    assert!(list_broker_requests(&ToolPaths::from_root(&tmp.path), clock.now_unix_ms()).is_empty());

    // 5 rules accepted (artificial 4-rule cap removed); >64 rules rejected
    let five: Vec<Value> = (0..5)
        .map(|i| {
            json!({
                "id": format!("m{i}"),
                "name": format!("M{i}"),
                "enabled": true,
                "listenAddress": "0.0.0.0",
                "listenPort": 16000 + i,
                "connectAddress": "127.0.0.1",
                "connectPort": 31000 + i
            })
        })
        .collect();
    let five_ok = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": five }),
    )
    .await
    .unwrap();
    assert_eq!(five_ok["state"], "permission-required");
    let five_tok = five_ok["error"]["details"]["requestToken"].as_str().unwrap();
    let _ = cancel_broker_request(&ToolPaths::from_root(&tmp.path), five_tok);

    let too_many_list: Vec<Value> = (0..65)
        .map(|i| {
            json!({
                "id": format!("m{i}"),
                "name": format!("M{i}"),
                "enabled": true,
                "listenAddress": "0.0.0.0",
                "listenPort": 17000 + i,
                "connectAddress": "127.0.0.1",
                "connectPort": 32000 + i
            })
        })
        .collect();
    let too_many = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": too_many_list }),
    )
    .await
    .unwrap();
    assert_eq!(too_many["error"]["code"], "MPT_VALIDATION_FAILED");

    // Conflicting listener on apply rejected (mpt-broker Ensure will not overwrite)
    let conflict = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({
            "mappings": [{
                "id": "conflict",
                "name": "Conflict",
                "enabled": true,
                "listenAddress": "0.0.0.0",
                "listenPort": 15555,
                "connectAddress": "127.0.0.1",
                "connectPort": 39999
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(conflict["error"]["code"], "MPT_VALIDATION_FAILED");
    assert_eq!(conflict["error"]["details"]["requiresRevertFirst"], true);

    // Duplicate JSON keys and oversized file rejected by strict parser
    let dup_json = br#"{"schemaVersion":2,"schemaVersion":2}"#;
    assert!(validate_broker_request_bytes(dup_json, &"a".repeat(32), clock.now_unix_ms(), false).is_err());
    let huge = vec![b' '; 64 * 1024 + 1];
    assert!(validate_broker_request_bytes(&huge, &"a".repeat(32), clock.now_unix_ms(), false).is_err());

    // User-install broker layout check mirrors mpt-broker/src/protected.rs
    let install_root = tmp.path.join("install");
    let ok_rust = install_root.join("Broker").join("mpt-broker.exe");
    let bad_name = install_root.join("Broker").join("evil.exe");
    let bad_depth = install_root.join("a").join("b").join("Broker").join("mpt-broker.exe");
    for p in [&ok_rust, &bad_name, &bad_depth] {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"MZ").unwrap();
    }
    assert!(is_valid_user_install_broker_under(&install_root, &ok_rust));
    assert!(!is_valid_user_install_broker_under(&install_root, &bad_name));
    assert!(!is_valid_user_install_broker_under(&install_root, &bad_depth));
}

#[tokio::test]
async fn broker_approval_rejects_tamper_binary_change_expiry_and_maps_exit_codes() {
    let tmp = TempRoot::new("broker_approve");
    let paths = ToolPaths::from_root(&tmp.path);
    let clock = Arc::new(MockClock::new(1_798_257_000_000));
    let broker_v1 = make_fake_broker(&tmp.path, b"MZ-broker-v1");
    let broker_v2 = make_fake_broker(&tmp.path, b"MZ-broker-v2");
    let resolver = Arc::new(FixedBrokerResolver::available(broker_v1.clone()));
    let launcher = Arc::new(FakeBrokerLauncher::new(|_, _| Ok(0)));
    let runner = Arc::new(MockRunner::new(|req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, "")
        } else {
            ok_res(&req.program, "")
        }
    }));

    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner,
            tcp: Arc::new(MockTcp::new(&[])),
            clock: clock.clone(),
            broker_launch_resolver: resolver.clone(),
            broker_launcher: launcher.clone(),
            is_windows: true,
            is_macos: false,
            ..Default::default()
        },
    );

    let mapping = json!([{
        "id": "m1",
        "name": "M1",
        "enabled": true,
        "listenAddress": "0.0.0.0",
        "listenPort": 15560,
        "connectAddress": "127.0.0.1",
        "connectPort": 30560
    }]);

    // 1. Default DisabledBrokerLauncher never elevates
    let staged = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": mapping }),
    )
    .await
    .unwrap();
    let tok1 = staged["error"]["details"]["requestToken"].as_str().unwrap().to_string();
    let dig1 = staged["error"]["details"]["requestDigest"].as_str().unwrap().to_string();
    let disabled_outcome = approve_broker_request(
        &paths,
        &tok1,
        Some(&dig1),
        resolver.as_ref(),
        &DisabledBrokerLauncher,
        clock.now_unix_ms(),
        &CancellationToken::new(),
    )
    .await;
    assert!(matches!(disabled_outcome, BrokerExecutionOutcome::ApprovalRequired { .. }));

    // 2. Wrong expectedDigest rejected WITHOUT deleting valid request
    let bad_dig = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok1, "expectedDigest": "0".repeat(64) }),
    )
    .await
    .unwrap();
    assert_eq!(bad_dig["error"]["code"], "MPT_VALIDATION_FAILED");
    assert_eq!(list_broker_requests(&paths, clock.now_unix_ms()).len(), 1);
    assert_eq!(launcher.call_count(), 0);

    // 3. UAC cancel keeps pending request intact
    launcher.set_handler(|_, _| Err(BrokerLaunchError::UacCancelled("用户取消 UAC".into())));
    let uac = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok1, "expectedDigest": dig1 }),
    )
    .await
    .unwrap();
    assert_eq!(uac["state"], "permission-required");
    assert_eq!(list_broker_requests(&paths, clock.now_unix_ms()).len(), 1);

    // 4. Exit 10 (noop) returns changed=false and consumes single-use request
    launcher.set_handler(|_, _| Ok(10));
    let noop = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok1, "expectedDigest": dig1 }),
    )
    .await
    .unwrap();
    assert_eq!(noop["ok"], true);
    assert_eq!(noop["data"]["exitCode"], 10);
    assert_eq!(noop["data"]["changed"], false);
    assert!(list_broker_requests(&paths, clock.now_unix_ms()).is_empty());

    // 5. Disk tampering rejected BEFORE launcher is invoked
    let before = launcher.call_count();
    let staged2 = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": mapping }),
    )
    .await
    .unwrap();
    let tok2 = staged2["error"]["details"]["requestToken"].as_str().unwrap().to_string();
    let dig2 = staged2["error"]["details"]["requestDigest"].as_str().unwrap().to_string();
    let path2 = PathBuf::from(staged2["error"]["details"]["requestFile"].as_str().unwrap());
    let mut tampered = fs::read_to_string(&path2).unwrap();
    tampered.push(' ');
    fs::write(&path2, tampered).unwrap();
    let tampered_res = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok2, "expectedDigest": dig2 }),
    )
    .await
    .unwrap();
    assert_eq!(tampered_res["error"]["code"], "MPT_VALIDATION_FAILED");
    assert_eq!(launcher.call_count(), before);

    // 6. Broker binary replacement rejected BEFORE launcher is invoked
    let staged3 = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": mapping }),
    )
    .await
    .unwrap();
    let tok3 = staged3["error"]["details"]["requestToken"].as_str().unwrap().to_string();
    resolver.set(Ok(broker_v2));
    let swapped = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok3 }),
    )
    .await
    .unwrap();
    assert_eq!(swapped["error"]["code"], "MPT_VALIDATION_FAILED");
    assert_eq!(launcher.call_count(), before);

    // 7. Expired request rejected BEFORE launcher is invoked
    resolver.set(Ok(broker_v1));
    let staged4 = execute(
        &tmp.path,
        "adb-forwarder.portproxy.apply",
        json!({ "mappings": mapping }),
    )
    .await
    .unwrap();
    let tok4 = staged4["error"]["details"]["requestToken"].as_str().unwrap().to_string();
    clock.advance_ms(301_000);
    let expired = execute(
        &tmp.path,
        "adb-forwarder.broker.requests.approve",
        json!({ "token": tok4 }),
    )
    .await
    .unwrap();
    assert_eq!(expired["error"]["code"], "MPT_VALIDATION_FAILED");
    assert_eq!(launcher.call_count(), before);

    // 8. Exit codes 1, 2, 3, 4 map accurately
    for (exit_code, expected_code) in [
        (1, "MPT_RUNTIME_UNAVAILABLE"),
        (2, "MPT_VALIDATION_FAILED"),
        (3, "MPT_VALIDATION_FAILED"),
        (4, "MPT_RUNTIME_UNAVAILABLE"),
    ] {
        let staged_n = execute(
            &tmp.path,
            "adb-forwarder.portproxy.apply",
            json!({ "mappings": mapping }),
        )
        .await
        .unwrap();
        let tok_n = staged_n["error"]["details"]["requestToken"].as_str().unwrap().to_string();
        launcher.set_handler(move |_, _| Ok(exit_code));
        let res = execute(
            &tmp.path,
            "adb-forwarder.broker.requests.approve",
            json!({ "token": tok_n }),
        )
        .await
        .unwrap();
        assert_eq!(res["ok"], false);
        assert_eq!(res["error"]["code"], expected_code);
        assert_eq!(res["error"]["details"]["exitCode"], exit_code);
    }
}

#[tokio::test]
async fn workflow_two_step_broker_adoption_noop_external_and_partial_cleanup() {
    let tmp = TempRoot::new("wf_broker_two_step");
    let paths = ToolPaths::from_root(&tmp.path);
    let broker = make_fake_broker(&tmp.path, b"MZ-wf-broker");
    let resolver = Arc::new(FixedBrokerResolver::available(broker));
    let has_pp = Arc::new(Mutex::new(false));
    let has_pp_runner = has_pp.clone();
    let endpoints = Arc::new(Mutex::new(HashMap::<String, String>::new()));
    let ep_runner = endpoints.clone();
    let runner = Arc::new(MockRunner::new(move |req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            let text = if *has_pp_runner.lock().unwrap() {
                "0.0.0.0 15557 127.0.0.1 15556\n"
            } else {
                ""
            };
            ok_res(&req.program, text)
        } else if req.args.iter().any(|a| a == "version") {
            ok_res(&req.program, "Android Debug Bridge version 1.0.41")
        } else if req.args.iter().any(|a| a == "devices") {
            let mut lines = vec![
                "List of devices attached".to_string(),
                "USB12345 device model:Pixel".to_string(),
            ];
            for (ep, st) in ep_runner.lock().unwrap().iter() {
                lines.push(format!("{ep} {st}"));
            }
            ok_res(&req.program, &lines.join("\n"))
        } else if req.args.iter().any(|a| a == "getprop") {
            ok_res(&req.program, "5555")
        } else if req.args.first().map(String::as_str) == Some("connect") {
            ep_runner
                .lock()
                .unwrap()
                .insert(req.args[1].clone(), "device".to_string());
            ok_res(&req.program, &format!("connected to {}", req.args[1]))
        } else if req.args.first().map(String::as_str) == Some("disconnect") {
            if req.args[1].ends_with("15557") {
                return ProcessResult::failed(&req.program, 1, "simulated disconnect error");
            }
            ep_runner.lock().unwrap().remove(&req.args[1]);
            ok_res(&req.program, "disconnected")
        } else {
            ok_res(&req.program, "")
        }
    }));

    let has_pp_launch = has_pp.clone();
    let launcher = Arc::new(FakeBrokerLauncher::new(move |_, args| {
        if args.iter().any(|a| a == "execute-request") {
            *has_pp_launch.lock().unwrap() = true;
        }
        Ok(0)
    }));
    let clock = Arc::new(MockClock { auto_advance:true, ..MockClock::new(1_798_257_000_000) });
    let tcp = Arc::new(MockTcp::new(&[]));
    let key = derive_portable_key_from("wf", "host", "/tmp/wf");
    let env = WorkflowEnv {
        paths: &paths,
        adb_path: "adb",
        ssh_path: "ssh",
        ssh_forward_path: "ssh",
        is_windows: true,
        runner: runner.as_ref(),
        tcp: tcp.as_ref(),
        clock: clock.as_ref(),
        state_key: Some(&key),
    };
    let broker_rt = BrokerRuntime {
        launch_resolver: resolver.as_ref(),
        launcher: launcher.as_ref(),
    };
    let req = AdbForwardRequest {
        device_serial: "USB12345".into(),
        local_forward_port: 15556,
        shared_port: 15557,
        device_port: 5555,
        include_ssh: false,
        remote_host: "r743".into(),
        remote_adb_path: "/android/adb".into(),
        connection_mode: ConnectionMode::Wired,
    };

    // 1. First run stages Ensure request (does NOT invoke launcher yet!)
    let staged = run_forward_with_broker(
        &env,
        &broker_rt,
        &req,
        None,
        Some("stage rule"),
        false,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(staged.approval_required);
    assert!(staged.cleanup_state.port_proxy_requested);
    assert!(staged.cleanup_state.pending_broker_token.is_some());
    assert_eq!(launcher.call_count(), 0);

    // 2. Retry executes staged approval (exit 0) -> verifies rule -> adopts ownership
    let resumed = run_forward_with_broker(
        &env,
        &broker_rt,
        &req,
        Some(staged.cleanup_state),
        None,
        true,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(resumed.success, "{}", resumed.message);
    assert!(resumed.cleanup_state.port_proxy_owned);
    assert!(!resumed.cleanup_state.port_proxy_requested);
    assert_eq!(launcher.call_count(), 1);
    let recorded_args = &launcher.calls()[0].1;
    assert_eq!(recorded_args[0], "portproxy");
    assert_eq!(recorded_args[1], "execute-request");
    assert_eq!(recorded_args[2], "--request-file");
    assert_eq!(recorded_args[4], "--token");
    assert_eq!(recorded_args[6], "--digest");
    assert_eq!(recorded_args[8], "--broker-sha256");

    // 3. Cleanup with partial disconnect failure retains ONLY undisconnected endpoint
    let partial = cleanup_forward_with_broker(
        &env,
        &broker_rt,
        &req,
        CleanupState {
            connected_endpoints: vec!["127.0.0.1:15556".into(), "127.0.0.1:15557".into()],
            ..Default::default()
        },
        None,
        false,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(!partial.success);
    assert_eq!(
        partial.cleanup_state.connected_endpoints,
        vec!["127.0.0.1:15557".to_string()]
    );

    // 4. Cleanup of owned portproxy stages Remove, then retry with exit 0 clears ownership
    let remove_staged = cleanup_forward_with_broker(
        &env,
        &broker_rt,
        &req,
        CleanupState {
            port_proxy_owned: true,
            ..Default::default()
        },
        None,
        false,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(remove_staged.approval_required);
    assert_eq!(
        remove_staged.cleanup_state.pending_broker_action.as_deref(),
        Some("Remove")
    );
    let has_pp_remove = has_pp.clone();
    launcher.set_handler(move |_, _| {
        *has_pp_remove.lock().unwrap() = false;
        Ok(0)
    });
    let removed = cleanup_forward_with_broker(
        &env,
        &broker_rt,
        &req,
        remove_staged.cleanup_state,
        None,
        true,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(removed.success, "{}", removed.message);
    assert!(!removed.cleanup_state.port_proxy_owned);
}

#[tokio::test]
async fn cancellation_stops_commands_and_command_cancel_targets_invocation_id() {
    let tmp = TempRoot::new("cancel");
    let runner = Arc::new(MockRunner::new(|req| ok_res(&req.program, SAMPLE_ADB_DEVICES)));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: Arc::new(MockClock::new(1_798_257_000_000)),
            is_windows: true,
            is_macos: false,
            ..Default::default()
        },
    );

    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();

    for cmd in ["refresh", "moduleStatus", "adb-forwarder.diagnostics.summary"] {
        let err = execute_with_cancel(&tmp.path, cmd, json!({}), pre_cancelled.clone())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("MPT_COMMAND_CANCELLED"), "cmd={cmd} err={err}");
    }
    assert!(runner.recorded_calls().is_empty());

    // command.cancel cancels registered invocationId without self-collision
    let rt = runtime_for(&tmp.path);
    let target_tok = CancellationToken::new();
    let _guard = rt.register_command_cancel("inv-42", target_tok.clone());
    let cancel_res = execute(
        &tmp.path,
        "adb-forwarder.command.cancel",
        json!({ "invocationId": "inv-42" }),
    )
    .await
    .unwrap();
    assert_eq!(cancel_res["canceled"], true);
    assert!(target_tok.is_cancelled());
}

#[tokio::test]
async fn log_rotation_preserves_history_redacts_secrets_and_reports_stats() {
    let tmp = TempRoot::new("logrot");
    let paths = ToolPaths::from_root(&tmp.path);
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: Arc::new(MockRunner::new(|req| ok_res(&req.program, ""))),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: Arc::new(MockClock::new(1_798_257_000_000)),
            log_policy: LogRotationPolicy {
                max_bytes: 500,
                max_backups: 2,
            },
            is_windows: true,
            is_macos: false,
            ..Default::default()
        },
    );

    let rt = runtime_for(&tmp.path);
    for i in 0..10 {
        rt.record_activity(
            "info",
            &format!("entry-{i} payload-padding-0123456789abcdef token=supersecret{i}"),
        )
        .await;
    }

    let stats = rt.log_stats();
    assert_eq!(stats.rotation_count, 2);
    assert_eq!(stats.rotated_files, 2);
    assert!(stats.last_error.is_empty());

    // Append a corrupt line to verify tail reader skips it cleanly
    fs::OpenOptions::new()
        .append(true)
        .open(&paths.service_log_path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{{not-valid-json")
        })
        .unwrap();

    let tail = execute(&tmp.path, "adb-forwarder.logs.tail", json!({ "limit": 8 }))
        .await
        .unwrap();
    let logs = tail["logs"].as_array().unwrap();
    assert_eq!(logs.len(), 8);
    assert!(logs[0]["message"].as_str().unwrap().contains("entry-9"));
    for entry in logs {
        let msg = entry["message"].as_str().unwrap();
        assert!(!msg.contains("supersecret"));
        assert!(msg.contains("token=****"));
    }
}

#[tokio::test]
async fn strict_config_validation_atomic_save_and_platform_aware_module_status() {
    // Reject corrupt devices.ini variants, while ignoring unknown sections and defaulting omitted Wi-Fi fields
    assert!(parse_devices_ini("orphan=1\n").is_err());
    assert!(parse_devices_ini("[Unknown]\na=1\n").is_ok());
    let defaulted_wifi = parse_devices_ini("[WifiAdb:Home]\nusbSerial=U\nhost=1.2.3.4\n").unwrap();
    assert_eq!(defaulted_wifi.wifi_devices.len(), 1);
    assert!(defaulted_wifi.wifi_devices[0].enabled);
    assert_eq!(defaulted_wifi.wifi_devices[0].port, 5555);
    assert_eq!(defaulted_wifi.wifi_devices[0].interval_seconds, 60);
    assert!(parse_devices_ini("[ForwardDevices]\nUSB=50536\n").is_err());
    assert!(parse_devices_ini("[ForwardDevices]\nA=15555\nA=15556\n").is_err());
    assert!(parse_devices_ini("[ForwardDevices]\nA=15555\nB=15555\n").is_err());
    assert!(parse_devices_ini("[WifiAdb:Home]\nenabled=maybe\nusbSerial=U\nhost=1.2.3.4\nport=5555\nintervalSeconds=60\n").is_err());
    assert!(parse_devices_ini("[WifiAdb:Home]\nenabled=true\nusbSerial=U\nport=5555\nintervalSeconds=60\n").is_err());
    assert!(parse_devices_ini("[WifiAdb:Home]\nenabled=true\nenabled=false\nusbSerial=U\nhost=1.2.3.4\nport=5555\nintervalSeconds=60\n").is_err());
    assert!(parse_devices_ini("[WifiAdb:Home]\nenabled=true\nusbSerial=U\nhost=1.2.3.4\nport=65535\nintervalSeconds=60\n").is_ok());

    let tmp = TempRoot::new("strict_cfg");
    let paths = ToolPaths::from_root(&tmp.path);
    DeviceConfiguration {
        forward_devices: vec![ForwardDeviceConfig {
            device_id: "USB-KEEP".into(),
            port: 15555,
        }],
        wakeup_pad_device_id: String::new(),
        wifi_devices: Vec::new(),
    }
    .save_to_path(&paths.config_path)
    .unwrap();
    let before_ini = fs::read_to_string(&paths.config_path).unwrap();

    // Empty adbPath must fail BEFORE mutating devices.ini
    let err = execute(
        &tmp.path,
        "adb-forwarder.config.save",
        json!({
            "adbPath": "   ",
            "config": {
                "forwardDevices": [{ "deviceId": "USB-NEW", "port": 15560 }],
                "wakeupPadDeviceId": "",
                "wifiDevices": []
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("MPT_VALIDATION_FAILED"));
    assert_eq!(fs::read_to_string(&paths.config_path).unwrap(), before_ini);

    // Unsafe listenAddress rejected in updateSettings
    let bad_addr = execute(
        &tmp.path,
        "updateSettings",
        json!({
            "expectedRevision": 1,
            "patch": {
                "mappings": [{
                    "id": "bad",
                    "name": "Bad",
                    "enabled": true,
                    "listenAddress": "0.0.0.0;calc",
                    "listenPort": 15555,
                    "connectAddress": "127.0.0.1",
                    "connectPort": 30555
                }]
            }
        }),
    )
    .await
    .unwrap_err();
    assert!(bad_addr.to_string().contains("MPT_VALIDATION_FAILED"));

    // Public portproxy readiness requires 0.0.0.0 listener (not 127.0.0.1)
    let runner = Arc::new(MockRunner::new(|req| {
        if req.program.to_ascii_lowercase().contains("netsh") {
            ok_res(&req.program, "127.0.0.1 15555 127.0.0.1 30555\n")
        } else if req.args.iter().any(|a| a == "version") {
            ok_res(&req.program, "Android Debug Bridge version 1.0.41")
        } else if req.args.iter().any(|a| a == "devices") {
            ok_res(&req.program, "List of devices attached\nUSB-KEEP device\n")
        } else {
            ok_res(&req.program, "")
        }
    }));
    install_hooks(
        &tmp.path,
        RuntimeHooks {
            runner: runner.clone(),
            tcp: Arc::new(MockTcp::new(&[])),
            clock: Arc::new(MockClock::new(1_798_257_000_000)),
            is_windows: false,
            is_macos: true,
            ..Default::default()
        },
    );
    let rt = runtime_for(&tmp.path);
    let st = rt.refresh_once(true, &CancellationToken::new()).await.unwrap();
    assert!(!st.forward_devices[0].port_proxy_ready);

    // On macOS, healthy ADB/config/logs yields moduleStatus.state == "running"
    let mod_status = execute(&tmp.path, "moduleStatus", json!({})).await.unwrap();
    assert_eq!(mod_status["status"]["state"], "running");
    assert_eq!(mod_status["status"]["platform"], "macos");

    // Corrupt settings.json is surfaced cleanly via inspect_settings and moduleStatus
    fs::create_dir_all(paths.settings_path.parent().unwrap()).unwrap();
    fs::write(&paths.settings_path, "{broken").unwrap();
    assert!(!inspect_settings(&paths).settings_error.is_empty());
    let degraded = execute(&tmp.path, "moduleStatus", json!({})).await.unwrap();
    assert_eq!(degraded["status"]["state"], "degraded");
    assert!(degraded["status"]["activeAlerts"].as_u64().unwrap() >= 1);
}
