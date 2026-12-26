use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use mpt_broker::audit::{AuditLog, BrokerAuditEntry};
use mpt_broker::brokers::{
    BrokerOperationResult, NetworkBroker, NetworkBrokerBackend, PortProxyChangeSet, PortProxyRule,
};
use mpt_broker::cli::{BrokerRoute, parse_route};
use mpt_broker::file_handles::{
    ElevatedFileHandleDiagnosticClient, HandleObservation, HandleProbeError, HandleProbeOutput,
    SystemFileHandleDiagnosticExecutor, SystemFileHandleExecutionContext, SystemHandleProbe,
    aggregate_observations, parse_fltmc_instances, path_group, sanitize_path_with_user,
};
use mpt_broker::lag_cleaner::{
    CleanupAction, CleanupItemResult, CleanupPlan, ElevatedCleanupClient,
    LocalLagCleanerCleanupExecutor, LocalLagCleanerExecutionContext, RemediationRisk,
    ServiceCleanupDefinition, ServiceRestarter,
};
use mpt_broker::nssm::{
    NssmElevatedClient, NssmExecError, NssmExecutionContext, NssmMigrationSnapshot,
    NssmReadResultError, NssmServiceApprovalExecutor, NssmServiceBackend, NssmServiceConfiguration,
    NssmServiceSnapshot, NssmServiceState, NssmStartupType, OPERATION_ALLOWLIST,
    is_valid_hook_name, materialize_executable_into, priority_constant, quote_windows_argument,
    validate_affinity_spec, validate_arguments, validate_root, validate_secret_pipe_name,
    validate_service_name, verify_broker_self_hash, write_result,
};
use mpt_broker::portproxy::{
    AdbPortProxyApprovalClient, AdbPortProxyApprovalExecutionContext, AdbPortProxyApprovalExecutor,
    AdbPortProxyPreState,
};
use mpt_broker::protected::{sha256_bytes, sha256_file};
use mpt_broker::task_installer::{
    HOST_FILE_NAME, TaskInstallerPaths, TaskSchedulerRunner, WindowsInputRemapTaskInstaller,
    build_task_xml,
};
use mpt_broker::time_util::{Timestamp, ZeroizingSecret, random_hex_token};
use serde_json::{Map, Value, json};

fn temp_dir(label: &str) -> PathBuf {
    let ts = Timestamp::now_utc();
    let nonce = random_hex_token(8).unwrap();
    let dir = std::env::temp_dir().join(format!(
        "mpt-broker-it-{label}-{}-{}-{nonce}",
        std::process::id(),
        ts.unix_secs()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn rule(listen_port: i32, connect_port: i32) -> PortProxyRule {
    PortProxyRule {
        listen_address: "127.0.0.1".to_owned(),
        listen_port,
        connect_address: "127.0.0.1".to_owned(),
        connect_port,
    }
}

fn fake_broker_exe(dir: &Path) -> (PathBuf, String) {
    let exe = dir.join("mpt-broker.exe");
    fs::write(&exe, b"MZ-test-broker-fixture").unwrap();
    let hash = sha256_file(&exe).unwrap();
    (exe, hash)
}

// ---------------------------------------------------------------------------
// CLI routing (no arbitrary command surface)
// ---------------------------------------------------------------------------

#[test]
fn cli_accepts_only_declared_compatibility_routes() {
    let default = PathBuf::from("C:/mpt-data");
    let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();

    assert!(matches!(
        parse_route(
            &s(&["input-remap", "install", "--source", "C:/a.exe"]),
            None,
            default.clone()
        ),
        Some(BrokerRoute::InputRemapInstall { .. })
    ));
    assert!(matches!(
        parse_route(&s(&["input-remap", "uninstall"]), None, default.clone()),
        Some(BrokerRoute::InputRemapUninstall { .. })
    ));
    assert!(matches!(
        parse_route(
            &s(&["input-remap", "win-space-shift"]),
            Some("C:/env-root"),
            default.clone()
        ),
        Some(BrokerRoute::InputRemapRun { data_root }) if data_root == *"C:/env-root"
    ));
    assert!(matches!(
        parse_route(&s(&["portproxy", "execute-request"]), None, default.clone()),
        Some(BrokerRoute::PortProxyExecute { .. })
    ));
    assert!(matches!(
        parse_route(&s(&["diagnostics", "file-handles"]), None, default.clone()),
        Some(BrokerRoute::DiagnosticsFileHandles { .. })
    ));
    assert!(matches!(
        parse_route(&s(&["cleanup", "local-lag-cleaner"]), None, default.clone()),
        Some(BrokerRoute::CleanupLocalLagCleaner { .. })
    ));
    assert!(matches!(
        parse_route(
            &s(&["nssm-service", "execute-request"]),
            None,
            default.clone()
        ),
        Some(BrokerRoute::NssmServiceExecute { .. })
    ));

    // Reject missing args, missing --source, and arbitrary commands.
    assert!(parse_route(&[], None, default.clone()).is_none());
    assert!(parse_route(&s(&["input-remap"]), None, default.clone()).is_none());
    assert!(parse_route(&s(&["input-remap", "install"]), None, default.clone()).is_none());
    assert!(parse_route(&s(&["shell", "exec", "cmd.exe"]), None, default.clone()).is_none());
    assert!(parse_route(&s(&["cmd.exe", "/c", "whoami"]), None, default.clone()).is_none());
    assert!(parse_route(&s(&["portproxy", "apply"]), None, default).is_none());
}

// ---------------------------------------------------------------------------
// Portproxy security parity tests
// ---------------------------------------------------------------------------

type ListOverride = Box<dyn Fn(usize) -> Result<Vec<PortProxyRule>, String> + Send + Sync>;

struct MutableNetwork {
    rules: Mutex<Vec<PortProxyRule>>,
    list_count: AtomicUsize,
    apply_count: AtomicUsize,
    remove_count: AtomicUsize,
    list_override: Option<ListOverride>,
    fail_apply_at: Option<usize>,
}

impl MutableNetwork {
    fn new(initial: Vec<PortProxyRule>) -> Self {
        Self {
            rules: Mutex::new(initial),
            list_count: AtomicUsize::new(0),
            apply_count: AtomicUsize::new(0),
            remove_count: AtomicUsize::new(0),
            list_override: None,
            fail_apply_at: None,
        }
    }
}

impl NetworkBrokerBackend for MutableNetwork {
    fn list_port_proxy_rules(&self) -> Result<Vec<PortProxyRule>, String> {
        let call = self.list_count.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(ref f) = self.list_override {
            return f(call);
        }
        Ok(self.rules.lock().unwrap().clone())
    }

    fn apply_port_proxy_rule(&self, r: &PortProxyRule) -> Result<BrokerOperationResult, String> {
        let call = self.apply_count.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_apply_at == Some(call) {
            return Ok(BrokerOperationResult::err(
                "failed",
                "simulated apply failure",
            ));
        }
        let mut guard = self.rules.lock().unwrap();
        if guard
            .iter()
            .any(|e| e.listen_address == r.listen_address && e.listen_port == r.listen_port)
        {
            return Ok(BrokerOperationResult::err(
                "conflict",
                "listener already exists",
            ));
        }
        guard.push(r.clone());
        Ok(BrokerOperationResult::ok("success", "applied"))
    }

    fn remove_port_proxy_rule(&self, r: &PortProxyRule) -> Result<BrokerOperationResult, String> {
        self.remove_count.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.rules.lock().unwrap();
        guard.retain(|e| {
            !(e.listen_address == r.listen_address
                && e.listen_port == r.listen_port
                && e.connect_address == r.connect_address
                && e.connect_port == r.connect_port)
        });
        Ok(BrokerOperationResult::ok("success", "removed"))
    }
}

fn portproxy_ctx(
    dir: &Path,
    network: Arc<dyn NetworkBrokerBackend>,
    broker_path: PathBuf,
    now: Timestamp,
) -> AdbPortProxyApprovalExecutionContext {
    AdbPortProxyApprovalExecutionContext {
        network,
        broker_executable_path: broker_path,
        broker_path_trusted: true,
        request_root: dir.join("requests"),
        now,
        require_windows: false,
        use_named_mutex: false,
        reparse_stop_root: Some(dir.to_path_buf()),
        mutex_name: String::new(),
    }
}

#[test]
fn portproxy_two_step_consent_rejects_tampering_and_broker_replacement() {
    let dir = temp_dir("pp-consent");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let now = Timestamp::now_utc();
    let req_root = dir.join("requests");
    let staged = AdbPortProxyApprovalClient::stage_request(
        &req_root,
        &broker_path,
        &broker_hash,
        "Ensure",
        &[rule(65421, 65422)],
        &[],
        now,
    )
    .unwrap();

    // Broker binary changed -> rejected.
    let other_hash = "b".repeat(64);
    assert!(
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &other_hash, now)
            .unwrap_err()
            .contains("changed")
    );

    // Valid before tampering.
    assert!(AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).is_ok());

    // Tamper on disk -> rejected.
    let mut content = fs::read_to_string(&staged.request_path).unwrap();
    content.push(' ');
    fs::write(&staged.request_path, content).unwrap();
    assert!(
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now)
            .unwrap_err()
            .contains("changed on disk")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portproxy_executor_consumes_once_and_prevents_replay_and_drift() {
    let dir = temp_dir("pp-replay");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let now = Timestamp::now_utc();
    let net = Arc::new(MutableNetwork::new(vec![]));
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let staged = AdbPortProxyApprovalClient::stage_request(
        &dir.join("requests"),
        &broker_path,
        &broker_hash,
        "Ensure",
        &[rule(65421, 65422)],
        &[],
        now,
    )
    .unwrap();
    let args =
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).unwrap();
    let ctx = portproxy_ctx(&dir, net.clone(), broker_path, now);

    // Pass args after "portproxy execute-request"
    assert_eq!(
        AdbPortProxyApprovalExecutor::execute(&args[2..], &audit, &ctx),
        0
    );
    assert_ne!(
        AdbPortProxyApprovalExecutor::execute(&args[2..], &audit, &ctx),
        0
    );
    assert_eq!(net.apply_count.load(Ordering::SeqCst), 1);
    assert!(!staged.request_path.exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portproxy_concurrent_consumers_apply_at_most_once() {
    let dir = temp_dir("pp-race");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let now = Timestamp::now_utc();
    let net = Arc::new(MutableNetwork::new(vec![]));
    let audit = Arc::new(AuditLog::new(dir.join("audit.jsonl"), None).unwrap());
    let staged = AdbPortProxyApprovalClient::stage_request(
        &dir.join("requests"),
        &broker_path,
        &broker_hash,
        "Ensure",
        &[rule(65421, 65422)],
        &[],
        now,
    )
    .unwrap();
    let args = Arc::new(
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).unwrap(),
    );

    let mut handles = Vec::new();
    for _ in 0..4 {
        let a = Arc::clone(&args);
        let au = Arc::clone(&audit);
        let n = net.clone();
        let bp = broker_path.clone();
        let d = dir.clone();
        handles.push(std::thread::spawn(move || {
            let ctx = portproxy_ctx(&d, n, bp, now);
            AdbPortProxyApprovalExecutor::execute(&a[2..], &au, &ctx)
        }));
    }
    let codes: Vec<i32> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(codes.iter().filter(|&&c| c == 0).count(), 1, "codes={codes:?}");
    assert_eq!(net.apply_count.load(Ordering::SeqCst), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn portproxy_rejects_prestate_drift_rechecks_remove_and_rolls_back_on_failure() {
    let dir = temp_dir("pp-rollback");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let now = Timestamp::now_utc();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();

    // 1. Pre-state drift rejects before write.
    let drifted_net = Arc::new(MutableNetwork::new(vec![rule(65421, 65499)]));
    let staged = AdbPortProxyApprovalClient::stage_request(
        &dir.join("requests"),
        &broker_path,
        &broker_hash,
        "Ensure",
        &[rule(65421, 65422)],
        &[],
        now,
    )
    .unwrap();
    let args =
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).unwrap();
    assert_eq!(
        AdbPortProxyApprovalExecutor::execute(
            &args[2..],
            &audit,
            &portproxy_ctx(&dir, drifted_net.clone(), broker_path.clone(), now)
        ),
        3
    );
    assert_eq!(drifted_net.apply_count.load(Ordering::SeqCst), 0);

    // 2. Exact rule appearing between precheck and apply returns noop (10).
    let r = rule(65421, 65422);
    let r_clone = r.clone();
    let mut noop_net = MutableNetwork::new(vec![]);
    noop_net.list_override = Some(Box::new(move |call| {
        if call == 1 {
            Ok(vec![])
        } else {
            Ok(vec![r_clone.clone()])
        }
    }));
    let noop_net = Arc::new(noop_net);
    let staged = AdbPortProxyApprovalClient::stage_request(
        &dir.join("requests"),
        &broker_path,
        &broker_hash,
        "Ensure",
        std::slice::from_ref(&r),
        &[],
        now,
    )
    .unwrap();
    let args =
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).unwrap();
    assert_eq!(
        AdbPortProxyApprovalExecutor::execute(
            &args[2..],
            &audit,
            &portproxy_ctx(&dir, noop_net.clone(), broker_path.clone(), now)
        ),
        10
    );
    assert_eq!(noop_net.apply_count.load(Ordering::SeqCst), 0);

    // 3. Failure on second rule rolls back first rule.
    let mut fail_net = MutableNetwork::new(vec![]);
    fail_net.fail_apply_at = Some(2);
    let fail_net = Arc::new(fail_net);
    let staged = AdbPortProxyApprovalClient::stage_request(
        &dir.join("requests"),
        &broker_path,
        &broker_hash,
        "Ensure",
        &[rule(65421, 65422), rule(65423, 65424)],
        &[],
        now,
    )
    .unwrap();
    let args =
        AdbPortProxyApprovalClient::verify_before_launch(&staged, &broker_hash, now).unwrap();
    assert_eq!(
        AdbPortProxyApprovalExecutor::execute(
            &args[2..],
            &audit,
            &portproxy_ctx(&dir, fail_net.clone(), broker_path.clone(), now)
        ),
        1
    );
    assert_eq!(fail_net.apply_count.load(Ordering::SeqCst), 2);
    assert_eq!(fail_net.remove_count.load(Ordering::SeqCst), 1);
    assert!(fail_net.rules.lock().unwrap().is_empty());

    // 4. Oversized request rejected before JSON parsing.
    let token = random_hex_token(16).unwrap();
    let oversized_path = dir.join("requests").join(format!("{token}.json"));
    let oversized = "x".repeat(64 * 1024 + 1);
    fs::write(&oversized_path, &oversized).unwrap();
    let digest = sha256_bytes(oversized.as_bytes());
    let bad_args = vec![
        "--request-file".to_owned(),
        oversized_path.to_string_lossy().into_owned(),
        "--token".to_owned(),
        token,
        "--digest".to_owned(),
        digest,
        "--broker-sha256".to_owned(),
        broker_hash.clone(),
    ];
    assert_eq!(
        AdbPortProxyApprovalExecutor::execute(
            &bad_args,
            &audit,
            &portproxy_ctx(
                &dir,
                Arc::new(MutableNetwork::new(vec![])),
                broker_path,
                now
            )
        ),
        2
    );

    // 5. NetworkBroker changeset rollback + IPv6 canonicalization check.
    assert_eq!(AdbPortProxyPreState::normalize_address("::1"), "::1");
    assert_eq!(
        AdbPortProxyPreState::normalize_address("0:0:0:0:0:0:0:1"),
        "::1"
    );
    let mut cs_net = MutableNetwork::new(vec![]);
    cs_net.fail_apply_at = Some(2);
    let broker = NetworkBroker::new(&cs_net, &audit);
    let res = broker.apply_change_set(
        "adb-forwarder",
        &PortProxyChangeSet {
            apply: vec![rule(65430, 65431), rule(65432, 65433)],
            remove: vec![],
        },
        "test rollback",
    );
    assert!(!res.success);
    assert_eq!(res.state, "rolled-back");
    assert!(cs_net.rules.lock().unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// File handle diagnostics parity tests
// ---------------------------------------------------------------------------

struct FakeHandleProbe {
    result: HandleProbeOutput,
}

impl SystemHandleProbe for FakeHandleProbe {
    fn sample(
        &self,
        _file_type_index: u16,
        _expected_file_handles: u64,
        _maximum_samples: usize,
    ) -> Result<HandleProbeOutput, HandleProbeError> {
        Ok(self.result.clone())
    }
}

#[test]
fn file_handles_validates_envelope_writes_result_and_parses_fltmc() {
    let dir = temp_dir("fh");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let req_dir = dir.join("requests");
    fs::create_dir_all(&req_dir).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();

    let observations = vec![
        HandleObservation {
            file_kind: "Disk".to_owned(),
            path: sanitize_path_with_user(r"\Device\HarddiskVolume3\Users\Alice\a.log", "alice"),
        },
        HandleObservation {
            file_kind: "Disk".to_owned(),
            path: sanitize_path_with_user(r"\Device\HarddiskVolume3\Users\Alice\b.log", "alice"),
        },
        HandleObservation {
            file_kind: "Pipe".to_owned(),
            path: r"\Device\NamedPipe\foo".to_owned(),
        },
    ];
    let groups = aggregate_observations(&observations);
    assert_eq!(groups[0].path_group, r"\Device\HarddiskVolume3\Users");
    assert!(groups[0].examples[0].contains("%USERNAME%"));
    assert_eq!(path_group(r"\Device\NamedPipe\ipc"), r"\Device\NamedPipe");
    assert_eq!(
        path_group(r"\Device\Mup\server\share\file"),
        r"\Device\Mup\server\share"
    );

    let probe = Arc::new(FakeHandleProbe {
        result: HandleProbeOutput {
            total_file_handles: 100,
            requested_samples: 3,
            attempted_samples: 3,
            duplicated_samples: 3,
            resolved_path_samples: 3,
            debug_privilege_enabled: true,
            requires_kernel_driver: false,
            native_error_code: 0,
            summary: "ok".to_owned(),
            groups,
            filter_instances: parse_fltmc_instances(
                concat!(
                    "Filter Name                     Volume Name                              Altitude        Instance Name       Frame   VlStatus\r\n",
                    "------------------------------  ---------------------------------------  --------------  ------------------  ------  --------\r\n",
                    "WdFilter                        \\Device\\HarddiskVolume3                  328010          WdFilter Instance   0\r\n",
                ),
                "alice",
            ),
        },
    });
    let ctx = SystemFileHandleExecutionContext {
        probe,
        broker_executable_path: broker_path.clone(),
        request_directory: req_dir.clone(),
        now,
        require_windows: false,
        use_named_semaphore: false,
        reparse_stop_root: Some(dir.clone()),
    };

    // Empty args rejected and audited.
    assert_eq!(
        SystemFileHandleDiagnosticExecutor::execute(&[], &audit, &ctx),
        3
    );
    let first = &audit.read_all()[0];
    assert_eq!(first.module_id, "local-lag-cleaner");
    assert_eq!(first.action_id, "system-file-handle-path-sample");
    assert_eq!(first.result, "rejected");

    // Valid request executes and produces matching result envelope.
    let token = random_hex_token(16).unwrap();
    let req_path = req_dir.join(format!("{token}.json"));
    let payload = json!({
        "schemaVersion": 1,
        "token": token,
        "moduleId": "local-lag-cleaner",
        "action": "system-file-handle-path-sample",
        "createdAt": now.to_rfc3339(),
        "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
        "fileTypeIndex": 37,
        "expectedFileHandles": 100,
        "maximumSamples": 64,
        "broker": {
            "path": broker_path.to_string_lossy(),
            "sha256": broker_hash,
        }
    });
    let bytes = serde_json::to_vec(&payload).unwrap();
    let digest = sha256_bytes(&bytes);
    fs::write(&req_path, &bytes).unwrap();
    let args = vec![
        "--request-file".to_owned(),
        req_path.to_string_lossy().into_owned(),
        "--token".to_owned(),
        token.clone(),
        "--digest".to_owned(),
        digest.clone(),
        "--broker-sha256".to_owned(),
        broker_hash,
    ];
    assert_eq!(
        SystemFileHandleDiagnosticExecutor::execute(&args, &audit, &ctx),
        0
    );

    let res_path = req_dir.join(format!("{token}.result.json"));
    let parsed =
        ElevatedFileHandleDiagnosticClient::validate_and_read_result(&res_path, &token, &digest)
            .unwrap();
    assert_eq!(parsed.attribution.total_file_handles, 100);
    assert_eq!(parsed.filter_instances.len(), 1);
    assert_eq!(parsed.filter_instances[0].filter_name, "WdFilter");

    // Wrong digest rejected.
    assert!(
        ElevatedFileHandleDiagnosticClient::validate_and_read_result(
            &res_path,
            &token,
            &"0".repeat(64)
        )
        .is_err()
    );

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// LocalLagCleaner elevated service restart parity tests
// ---------------------------------------------------------------------------

struct FakeRestarter {
    calls: Mutex<Vec<String>>,
}

impl ServiceRestarter for FakeRestarter {
    fn restart(&self, definition: ServiceCleanupDefinition) -> Vec<CleanupItemResult> {
        self.calls
            .lock()
            .unwrap()
            .push(definition.service_name.to_owned());
        vec![CleanupItemResult {
            target: definition.display_name.to_owned(),
            succeeded: true,
            message: "restarted".to_owned(),
        }]
    }
}

#[test]
fn lag_cleaner_enforces_consent_flags_confirmation_token_and_action_casing() {
    // Reject integer enum values in CleanupAction JSON.
    assert!(serde_json::from_str::<CleanupAction>("0").is_err());
    assert_eq!(
        serde_json::from_str::<CleanupAction>("\"remote-desktop\"").unwrap(),
        CleanupAction::RemoteDesktop
    );

    let dir = temp_dir("lag");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let req_dir = dir.join("requests");
    let state_dir = dir.join("state");
    fs::create_dir_all(&req_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let restarter = Arc::new(FakeRestarter {
        calls: Mutex::new(Vec::new()),
    });

    let write_plan = |plan_id: &str, conf: &str, action: CleanupAction| {
        let plan = CleanupPlan {
            plan_id: plan_id.to_owned(),
            confirmation_token: conf.to_owned(),
            action,
            created_at_utc: now.to_rfc3339(),
            expires_at_utc: now.checked_add_seconds(600).unwrap().to_rfc3339(),
            targets: vec![],
            scope: "TermService".to_owned(),
            impact: "disconnect".to_owned(),
            requires_administrator: true,
            may_disconnect_session: true,
            risk: RemediationRisk::High,
            is_reversible: false,
            preconditions: vec![],
            verification_plan: String::new(),
            recovery_plan: "reconnect".to_owned(),
            mcp_evidence: vec![],
        };
        fs::write(
            state_dir.join("pending-cleanup.json"),
            serde_json::to_vec(&plan).unwrap(),
        )
        .unwrap();
    };

    let make_req =
        |token: &str, plan_id: &str, conf: &str, allow_disconnect: bool, allow_restart: bool| {
            let path = req_dir.join(format!("{token}.json"));
            let body = json!({
                "schemaVersion": 1,
                "token": token,
                "moduleId": "local-lag-cleaner",
                "action": "service-restart",
                "createdAt": now.to_rfc3339(),
                "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
                "stateDirectory": state_dir.to_string_lossy(),
                "planId": plan_id,
                "expectedAction": "RemoteDesktop",
                "confirmationToken": conf,
                "allowDisconnect": allow_disconnect,
                "allowServiceRestart": allow_restart,
                "broker": {
                    "path": broker_path.to_string_lossy(),
                    "sha256": broker_hash,
                }
            });
            let bytes = serde_json::to_vec(&body).unwrap();
            let digest = sha256_bytes(&bytes);
            fs::write(&path, &bytes).unwrap();
            let args = vec![
                "--request-file".to_owned(),
                path.to_string_lossy().into_owned(),
                "--token".to_owned(),
                token.to_owned(),
                "--digest".to_owned(),
                digest.clone(),
                "--broker-sha256".to_owned(),
                broker_hash.clone(),
            ];
            (args, digest)
        };

    let ctx = LocalLagCleanerExecutionContext {
        restarter: restarter.clone(),
        broker_executable_path: broker_path.clone(),
        request_directory: req_dir.clone(),
        expected_state_directory: state_dir.clone(),
        is_elevated: true,
        now,
        require_windows: false,
        use_named_semaphore: false,
        reparse_stop_root: Some(dir.clone()),
    };

    let plan_id = "a".repeat(32);
    write_plan(&plan_id, "ABCD1234", CleanupAction::RemoteDesktop);

    // RemoteDesktop without allowDisconnect is rejected.
    let (args, _) = make_req(
        &random_hex_token(16).unwrap(),
        &plan_id,
        "ABCD1234",
        false,
        true,
    );
    assert_eq!(
        LocalLagCleanerCleanupExecutor::execute(&args, &audit, &ctx),
        3
    );
    assert!(restarter.calls.lock().unwrap().is_empty());

    // Wrong confirmation token is rejected.
    let (args, _) = make_req(
        &random_hex_token(16).unwrap(),
        &plan_id,
        "DEADBEEF",
        true,
        true,
    );
    assert_eq!(
        LocalLagCleanerCleanupExecutor::execute(&args, &audit, &ctx),
        3
    );
    assert!(restarter.calls.lock().unwrap().is_empty());

    // Explicit consent succeeds and consumes the pending plan.
    let ok_token = random_hex_token(16).unwrap();
    let (args, digest) = make_req(&ok_token, &plan_id, "abcd1234", true, true);
    assert_eq!(
        LocalLagCleanerCleanupExecutor::execute(&args, &audit, &ctx),
        0
    );
    assert_eq!(*restarter.calls.lock().unwrap(), vec!["TermService"]);
    assert!(!state_dir.join("pending-cleanup.json").exists());

    let res = ElevatedCleanupClient::validate_and_read_result(
        &req_dir.join(format!("{ok_token}.result.json")),
        &ok_token,
        &digest,
    )
    .unwrap();
    assert!(res.succeeded);
    assert_eq!(res.action, CleanupAction::RemoteDesktop);

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// NSSM security parity tests
// ---------------------------------------------------------------------------

struct FakeNssmBackend {
    images: Mutex<HashMap<String, String>>,
    states: Mutex<HashMap<String, NssmServiceState>>,
    fail_change: Mutex<bool>,
    snapshot_dir: PathBuf,
    staged_dir: PathBuf,
}

impl FakeNssmBackend {
    fn new(root: &Path) -> Self {
        Self {
            images: Mutex::new(HashMap::new()),
            states: Mutex::new(HashMap::new()),
            fail_change: Mutex::new(false),
            snapshot_dir: root.join("migrations"),
            staged_dir: root.join("bin"),
        }
    }
}

impl NssmServiceBackend for FakeNssmBackend {
    fn service_exists(&self, service_name: &str) -> bool {
        self.images.lock().unwrap().contains_key(service_name)
    }

    fn read_image_path(&self, service_name: &str) -> Result<String, NssmExecError> {
        self.images
            .lock()
            .unwrap()
            .get(service_name)
            .cloned()
            .ok_or_else(|| NssmExecError::invalid_op("missing service"))
    }

    fn query(&self, service_name: &str) -> Result<NssmServiceSnapshot, NssmExecError> {
        let image_path = self.read_image_path(service_name)?;
        let state = *self
            .states
            .lock()
            .unwrap()
            .get(service_name)
            .unwrap_or(&NssmServiceState::Stopped);
        Ok(NssmServiceSnapshot {
            name: service_name.to_owned(),
            display_name: service_name.to_owned(),
            description: String::new(),
            application: "C:/app.exe".to_owned(),
            image_path,
            state,
            startup_type: NssmStartupType::Automatic,
            process_id: 0,
            is_nssm_compatible: true,
            is_managed_by_csharp: false,
        })
    }

    fn create_event_source(&self, _executable_path: &Path) -> Result<(), NssmExecError> {
        Ok(())
    }

    fn install(
        &self,
        config: &NssmServiceConfiguration,
        _password: Option<&ZeroizingSecret>,
        executable_path: &Path,
    ) -> Result<(), NssmExecError> {
        self.images.lock().unwrap().insert(
            config.name.clone(),
            executable_path.to_string_lossy().into_owned(),
        );
        self.states
            .lock()
            .unwrap()
            .insert(config.name.clone(), NssmServiceState::Stopped);
        Ok(())
    }

    fn capture_snapshot(
        &self,
        service_name: &str,
        state: NssmServiceState,
    ) -> Result<NssmMigrationSnapshot, NssmExecError> {
        Ok(NssmMigrationSnapshot {
            schema_version: 1,
            service_name: service_name.to_owned(),
            original_image_path: self.read_image_path(service_name)?,
            configuration: serde_json::from_value(json!({ "name": service_name })).unwrap(),
            created_at: Timestamp::now_utc().to_rfc3339(),
            state,
            registry_keys: Some(vec![]),
        })
    }

    fn change(
        &self,
        _config: &NssmServiceConfiguration,
        _password: Option<&ZeroizingSecret>,
    ) -> Result<(), NssmExecError> {
        if *self.fail_change.lock().unwrap() {
            return Err(NssmExecError::invalid_op("simulated change failure"));
        }
        Ok(())
    }

    fn restore_snapshot(&self, snapshot: &NssmMigrationSnapshot) -> Result<(), NssmExecError> {
        self.images.lock().unwrap().insert(
            snapshot.service_name.clone(),
            snapshot.original_image_path.clone(),
        );
        Ok(())
    }

    fn delete(&self, service_name: &str) -> Result<(), NssmExecError> {
        self.images.lock().unwrap().remove(service_name);
        Ok(())
    }

    fn control(
        &self,
        service_name: &str,
        action: &str,
        _start_args: Option<&[String]>,
    ) -> Result<NssmServiceSnapshot, NssmExecError> {
        let next = match action {
            "start" | "continue" | "restart" => NssmServiceState::Running,
            "stop" => NssmServiceState::Stopped,
            "pause" => NssmServiceState::Paused,
            _ => NssmServiceState::Running,
        };
        self.states
            .lock()
            .unwrap()
            .insert(service_name.to_owned(), next);
        self.query(service_name)
    }

    fn migrate(&self, service_name: &str, executable_path: &Path) -> Result<(), NssmExecError> {
        self.images.lock().unwrap().insert(
            service_name.to_owned(),
            executable_path.to_string_lossy().into_owned(),
        );
        Ok(())
    }

    fn set_registry_parameter(
        &self,
        _service_name: &str,
        _parameter: &str,
        _subparameter: Option<&str>,
        _value: Option<&str>,
    ) -> Result<i32, NssmExecError> {
        Ok(1)
    }

    fn set_object_name_secure(
        &self,
        _service_name: &str,
        _subparameter: Option<&str>,
        _password: &ZeroizingSecret,
    ) -> Result<i32, NssmExecError> {
        Ok(1)
    }

    fn change_image_path(&self, service_name: &str, image_path: &str) -> Result<(), NssmExecError> {
        self.images
            .lock()
            .unwrap()
            .insert(service_name.to_owned(), image_path.to_owned());
        Ok(())
    }

    fn read_password_from_pipe(&self, pipe_name: &str) -> Result<ZeroizingSecret, NssmExecError> {
        validate_secret_pipe_name(pipe_name)?;
        Ok(ZeroizingSecret::from_str_copy("fixture-secret"))
    }

    fn materialize_protected_executable(&self, source: &Path) -> Result<PathBuf, NssmExecError> {
        materialize_executable_into(source, &self.staged_dir, false)
    }

    fn validate_protected_image_path(&self, raw_image_path: &str) -> Result<String, NssmExecError> {
        Ok(quote_windows_argument(raw_image_path))
    }

    fn migration_snapshot_path(
        &self,
        service_name: &str,
        create_dir: bool,
    ) -> Result<PathBuf, NssmExecError> {
        if create_dir {
            fs::create_dir_all(&self.snapshot_dir).unwrap();
        }
        Ok(self.snapshot_dir.join(format!("{service_name}.json")))
    }
}

fn nssm_envelope(
    token: &str,
    broker_path: &Path,
    broker_hash: &str,
    operation: &str,
    now: Timestamp,
) -> Map<String, Value> {
    json!({
        "schemaVersion": 1,
        "token": token,
        "moduleId": "nssm-manager",
        "operation": operation,
        "createdAt": now.to_rfc3339(),
        "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
        "arguments": {
            "serviceName": "mpt-test",
            "action": "stop",
            "expectedImagePath": "C:/orig/svc.exe"
        },
        "broker": {
            "path": broker_path.to_string_lossy(),
            "sha256": broker_hash
        }
    })
    .as_object()
    .unwrap()
    .clone()
}

#[test]
fn nssm_validates_envelope_allowlist_lifetime_and_broker_identity() {
    let dir = temp_dir("nssm-env");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let now = Timestamp::now_utc();
    let token = random_hex_token(16).unwrap();

    assert!(
        validate_root(
            &nssm_envelope(
                &token,
                &broker_path,
                &broker_hash,
                "nssm-manager.control",
                now
            ),
            &token,
            &broker_hash,
            &broker_path,
            now
        )
        .is_ok()
    );

    let mut extra = nssm_envelope(
        &token,
        &broker_path,
        &broker_hash,
        "nssm-manager.control",
        now,
    );
    extra.insert(
        "reason".to_owned(),
        Value::String("please elevate".to_owned()),
    );
    assert_eq!(
        validate_root(&extra, &token, &broker_hash, &broker_path, now)
            .unwrap_err()
            .message,
        "Request fields are invalid."
    );

    let mut bad_op = nssm_envelope(
        &token,
        &broker_path,
        &broker_hash,
        "nssm-manager.uninstall",
        now,
    );
    assert_eq!(
        validate_root(&bad_op, &token, &broker_hash, &broker_path, now)
            .unwrap_err()
            .message,
        "Operation is not allowed."
    );
    bad_op.insert(
        "operation".to_owned(),
        Value::String("NSSM-MANAGER.REMOVE".to_owned()),
    );
    assert_eq!(
        validate_root(&bad_op, &token, &broker_hash, &broker_path, now)
            .unwrap_err()
            .message,
        "Operation is not allowed."
    );

    let mut expired = nssm_envelope(
        &token,
        &broker_path,
        &broker_hash,
        "nssm-manager.control",
        now,
    );
    expired.insert(
        "expiresAt".to_owned(),
        Value::String(now.checked_add_seconds(-1).unwrap().to_rfc3339()),
    );
    assert_eq!(
        validate_root(&expired, &token, &broker_hash, &broker_path, now)
            .unwrap_err()
            .message,
        "Request lifetime is invalid."
    );

    assert_eq!(
        verify_broker_self_hash(&broker_path, &"b".repeat(64))
            .unwrap_err()
            .message,
        "Broker hash mismatch."
    );

    // Per-operation argument allowlist: no foreign key leakage, case-sensitive.
    let all_keys: Vec<&str> = OPERATION_ALLOWLIST
        .iter()
        .flat_map(|(_, keys)| keys.iter().copied())
        .collect();
    for (op, allowed) in OPERATION_ALLOWLIST {
        let mut accepted = Map::new();
        for k in *allowed {
            accepted.insert((*k).to_owned(), Value::String("value".to_owned()));
        }
        assert!(validate_arguments(op, &accepted).is_ok());

        for foreign in all_keys.iter().filter(|k| !allowed.contains(*k)) {
            let mut leaked = accepted.clone();
            leaked.insert((*foreign).to_owned(), Value::String("v".to_owned()));
            assert_eq!(
                validate_arguments(op, &leaked).unwrap_err().message,
                format!("Argument '{foreign}' is not allowed for {op}.")
            );
        }
        let mut recased = Map::new();
        recased.insert(
            allowed[0].to_ascii_uppercase(),
            Value::String("v".to_owned()),
        );
        assert!(validate_arguments(op, &recased).is_err());
    }

    assert!(validate_service_name("mpt-svc").is_ok());
    assert!(validate_service_name("bad/name").is_err());
    assert!(validate_service_name(r"bad\name").is_err());
    assert!(validate_secret_pipe_name("mpt-nssm-secret-1234").is_ok());
    assert!(validate_secret_pipe_name("evil-pipe").is_err());
    assert!(is_valid_hook_name("Exit", "Post"));
    assert!(!is_valid_hook_name("Exit", "Pre"));
    assert!(validate_affinity_spec("0-3,5"));
    assert!(!validate_affinity_spec("64"));
    assert_eq!(priority_constant("HIGH_PRIORITY_CLASS"), Some(0x80));
    assert!(NssmElevatedClient::requires_elevation(
        "nssm-manager.registry-set"
    ));
    assert!(!NssmElevatedClient::requires_elevation(
        "nssm-manager.uninstall"
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nssm_executor_handles_malformed_cli_migrate_rollback_and_result_binding() {
    let dir = temp_dir("nssm-exec");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let req_dir = dir.join("requests");
    fs::create_dir_all(&req_dir).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let backend = Arc::new(FakeNssmBackend::new(&dir));
    backend
        .images
        .lock()
        .unwrap()
        .insert("mpt-test".to_owned(), "C:/orig/service.exe".to_owned());
    backend
        .states
        .lock()
        .unwrap()
        .insert("mpt-test".to_owned(), NssmServiceState::Running);

    let ctx = NssmExecutionContext {
        backend: backend.clone(),
        broker_executable_path: broker_path.clone(),
        request_root: req_dir.clone(),
        verify_owner_sid: false,
        require_windows: false,
        now,
        reparse_stop_root: Some(dir.clone()),
    };

    // Malformed CLI exits 2 before touching disk.
    assert_eq!(NssmServiceApprovalExecutor::execute(&[], &audit, &ctx), 2);
    assert_eq!(
        NssmServiceApprovalExecutor::execute(
            &["--token".to_owned(), "short".to_owned()],
            &audit,
            &ctx
        ),
        2
    );

    // Stage nssm-manager.exe fixture & migrate.
    let nssm_src = dir.join("nssm-manager.exe");
    fs::write(&nssm_src, b"MZ-nssm-host-fixture").unwrap();
    let token = random_hex_token(16).unwrap();
    let req_path = req_dir.join(format!("{token}.json"));
    let body = json!({
        "schemaVersion": 1,
        "token": token,
        "moduleId": "nssm-manager",
        "operation": "nssm-manager.migrate",
        "createdAt": now.to_rfc3339(),
        "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
        "arguments": {
            "serviceName": "mpt-test",
            "executablePath": nssm_src.to_string_lossy(),
            "expectedImagePath": "C:/orig/service.exe"
        },
        "broker": {
            "path": broker_path.to_string_lossy(),
            "sha256": broker_hash
        }
    });
    let bytes = serde_json::to_vec(&body).unwrap();
    let digest = sha256_bytes(&bytes);
    fs::write(&req_path, &bytes).unwrap();
    let args = vec![
        "--request-file".to_owned(),
        req_path.to_string_lossy().into_owned(),
        "--token".to_owned(),
        token.clone(),
        "--digest".to_owned(),
        digest.clone(),
        "--broker-sha256".to_owned(),
        broker_hash.clone(),
    ];
    assert_eq!(NssmServiceApprovalExecutor::execute(&args, &audit, &ctx), 0);
    let migrated_image = backend.read_image_path("mpt-test").unwrap();
    assert!(migrated_image.contains("nssm-manager.exe"));

    // Result envelope bound strictly to token & digest.
    let res_path = req_dir.join(format!("{token}.result.json"));
    assert!(
        NssmElevatedClient::validate_and_read_result(
            &res_path,
            &token,
            &digest,
            "nssm-manager.migrate"
        )
        .is_ok()
    );
    assert!(
        NssmElevatedClient::validate_and_read_result(
            &res_path,
            &random_hex_token(16).unwrap(),
            &digest,
            "nssm-manager.migrate"
        )
        .is_err()
    );

    // Rollback restores original image path.
    let rb_token = random_hex_token(16).unwrap();
    let rb_path = req_dir.join(format!("{rb_token}.json"));
    let rb_body = json!({
        "schemaVersion": 1,
        "token": rb_token,
        "moduleId": "nssm-manager",
        "operation": "nssm-manager.rollback",
        "createdAt": now.to_rfc3339(),
        "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
        "arguments": {
            "serviceName": "mpt-test",
            "expectedImagePath": migrated_image
        },
        "broker": {
            "path": broker_path.to_string_lossy(),
            "sha256": broker_hash
        }
    });
    let rb_bytes = serde_json::to_vec(&rb_body).unwrap();
    let rb_digest = sha256_bytes(&rb_bytes);
    fs::write(&rb_path, &rb_bytes).unwrap();
    let rb_args = vec![
        "--request-file".to_owned(),
        rb_path.to_string_lossy().into_owned(),
        "--token".to_owned(),
        rb_token,
        "--digest".to_owned(),
        rb_digest,
        "--broker-sha256".to_owned(),
        broker_hash,
    ];
    assert_eq!(
        NssmServiceApprovalExecutor::execute(&rb_args, &audit, &ctx),
        0
    );
    assert_eq!(
        backend.read_image_path("mpt-test").unwrap(),
        "C:/orig/service.exe"
    );

    // Failed result surfaces remote exception type + nativeErrorCode.
    let fail_res = dir.join("fail.result.json");
    let fail_tok = random_hex_token(16).unwrap();
    let fail_dig = "6".repeat(64);
    write_result(
        &fail_res,
        &fail_tok,
        &fail_dig,
        false,
        "Service ImagePath changed after approval.",
        json!({
            "exceptionType": "System.InvalidOperationException",
            "nativeErrorCode": 1060
        }),
    )
    .unwrap();
    match NssmElevatedClient::validate_and_read_result(
        &fail_res,
        &fail_tok,
        &fail_dig,
        "nssm-manager.apply",
    ) {
        Err(NssmReadResultError::Remote(exc)) => {
            assert_eq!(exc.native_error_code, Some(1060));
            assert_eq!(exc.operation, "nssm-manager.apply");
        }
        other => panic!("expected remote exception, got {other:?}"),
    }

    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Input remap task installer parity tests
// ---------------------------------------------------------------------------

struct FakeTaskRunner {
    calls: Mutex<Vec<Vec<String>>>,
    fail_contains: Option<&'static str>,
}

impl TaskSchedulerRunner for FakeTaskRunner {
    fn run_schtasks(&self, args: &[String], _diagnostic_log: Option<&Path>) -> bool {
        self.calls.lock().unwrap().push(args.to_vec());
        if let Some(needle) = self.fail_contains
            && args.iter().any(|a| a == needle)
        {
            return false;
        }
        true
    }

    fn current_user_sid(&self) -> Result<String, String> {
        Ok("S-1-5-21-1000-2000-3000-1001".to_owned())
    }
}

#[test]
fn task_installer_builds_escaped_xml_installs_tracks_state_and_uninstalls() {
    let dir = temp_dir("task");
    let xml_data_root = Path::new(r"C:\data & <root>");
    let data_root = dir.join("data & root");
    let src_bad = dir.join("wrong.exe");
    let src_ok = dir.join(HOST_FILE_NAME);
    fs::write(&src_bad, b"MZ").unwrap();
    fs::write(&src_ok, b"MZ-remap-host").unwrap();

    let paths = TaskInstallerPaths {
        protected_host_path: dir
            .join("ProgramFiles")
            .join("InputRemap")
            .join(HOST_FILE_NAME),
        task_name: r"\MyPowerTools WinSpace Shift".to_owned(),
    };
    let runner = FakeTaskRunner {
        calls: Mutex::new(Vec::new()),
        fail_contains: None,
    };

    // XML escapes special characters cleanly.
    let xml = build_task_xml("S-1-5-21-1", &paths.protected_host_path, xml_data_root);
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&lt;root&gt;"));
    assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
    assert!(xml.contains("<RunLevel>HighestAvailable</RunLevel>"));

    // Invalid filename rejected with exit 2.
    assert_eq!(
        WindowsInputRemapTaskInstaller::install_with(&data_root, &src_bad, &paths, &runner, false),
        2
    );

    // Valid install succeeds (0), copies host, writes state, invokes /End, /Create, /Run.
    assert_eq!(
        WindowsInputRemapTaskInstaller::install_with(&data_root, &src_ok, &paths, &runner, false),
        0
    );
    assert!(paths.protected_host_path.is_file());
    assert!(WindowsInputRemapTaskInstaller::is_installed_for_source(
        &data_root,
        &src_ok,
        &paths.protected_host_path
    ));

    // Registration failure returns 3; start failure returns 4.
    let fail_create = FakeTaskRunner {
        calls: Mutex::new(Vec::new()),
        fail_contains: Some("/Create"),
    };
    assert_eq!(
        WindowsInputRemapTaskInstaller::install_with(
            &data_root,
            &src_ok,
            &paths,
            &fail_create,
            false
        ),
        3
    );
    let fail_run = FakeTaskRunner {
        calls: Mutex::new(Vec::new()),
        fail_contains: Some("/Run"),
    };
    assert_eq!(
        WindowsInputRemapTaskInstaller::install_with(&data_root, &src_ok, &paths, &fail_run, false),
        4
    );

    // Uninstall removes protected host and state.
    assert_eq!(
        WindowsInputRemapTaskInstaller::uninstall_with(&data_root, &paths, &runner, false),
        0
    );
    assert!(!paths.protected_host_path.exists());
    assert!(!WindowsInputRemapTaskInstaller::state_path(&data_root).exists());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn audit_entry_serializes_with_expected_schema() {
    let entry = BrokerAuditEntry::new(
        "adb-forwarder",
        "network.portproxy.apply",
        "elevated",
        "127.0.0.1:1->127.0.0.1:2",
        "reason",
        true,
        "success",
        "rollback",
    );
    let v = serde_json::to_value(&entry).unwrap();
    assert_eq!(v["ModuleId"], "adb-forwarder");
    assert_eq!(v["RequiresBroker"], true);
}

// ---------------------------------------------------------------------------
// BrokerClient, adb-forwarder adapter, NSSM settings, & second-pass regressions
// ---------------------------------------------------------------------------

use mpt_broker::client::{
    AdbForwarderPendingRequest, AdbPortProxyAction, AdbPortProxyOutcome, AdbPortProxyRequest,
    BrokerClient, BrokerClientError, BrokerClock, BrokerIdentityProvider, BrokerLaunchError,
    BrokerLaunchSpec, BrokerLauncher, BrokerPolicy, CleanerRestartRequest, CleanerServiceAction,
    FileHandleDiagnosticRequest, NssmControlAction, NssmOperation, NssmRequest,
    RemapRegistrationRequest, poll_authenticated_result_json,
};
use mpt_broker::nssm_settings::{
    NssmDumpServiceData, account_requires_password, affinity_mask_to_string,
    affinity_string_to_mask, apply_dependency_protocol, apply_env_protocol,
    canonicalize_affinity_spec, default_dword_for, default_string_for, format_double_null,
    format_nssm_dump_lines, is_virtual_account, nssm_core_quote, parse_nssm_number,
    split_hook_name, unformat_double_null_entries, validate_exit_subparameter,
    well_known_account_name,
};
use std::sync::atomic::AtomicBool;

fn make_pe_bytes(subsystem: u16) -> Vec<u8> {
    let mut bytes = vec![0u8; 256];
    bytes[0] = b'M';
    bytes[1] = b'Z';
    let pe_offset: u32 = 0x40;
    bytes[0x3C..0x40].copy_from_slice(&pe_offset.to_le_bytes());
    let off = pe_offset as usize;
    bytes[off..off + 4].copy_from_slice(b"PE\0\0");
    let opt = off + 24;
    bytes[opt..opt + 2].copy_from_slice(&0x010Bu16.to_le_bytes()); // PE32
    bytes[opt + 68..opt + 70].copy_from_slice(&subsystem.to_le_bytes());
    bytes
}

fn fake_gui_broker_exe(dir: &Path) -> (PathBuf, String) {
    let exe = dir.join("mpt-broker.exe");
    fs::write(&exe, make_pe_bytes(2)).unwrap();
    let hash = sha256_file(&exe).unwrap();
    (exe, hash)
}

struct FixedClock(Mutex<Timestamp>);

impl BrokerClock for FixedClock {
    fn now_utc(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }
}

struct FakeIdentity {
    sid: String,
    fail_verify: AtomicBool,
}

impl BrokerIdentityProvider for FakeIdentity {
    fn current_user_sid(&self) -> Result<String, String> {
        Ok(self.sid.clone())
    }

    fn protect_request_dir(&self, _dir: &Path, _caller_sid: &str) -> Result<(), String> {
        Ok(())
    }

    fn set_file_owner_sid(&self, _path: &Path, _caller_sid: &str) -> Result<(), String> {
        Ok(())
    }

    fn verify_file_owner(&self, _path: &Path, expected_sid: &str) -> Result<(), String> {
        if self.fail_verify.load(Ordering::SeqCst) || expected_sid != self.sid {
            return Err("Simulated owner SID mismatch.".to_owned());
        }
        Ok(())
    }
}

type LaunchHandler = Box<dyn Fn(&BrokerLaunchSpec) -> Result<i32, BrokerLaunchError> + Send + Sync>;

struct FakeLauncher {
    specs: Mutex<Vec<BrokerLaunchSpec>>,
    handler: LaunchHandler,
}

impl BrokerLauncher for FakeLauncher {
    fn launch_elevated_gui(
        &self,
        spec: &BrokerLaunchSpec,
        cancel: Option<&AtomicBool>,
    ) -> Result<i32, BrokerLaunchError> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(BrokerLaunchError::Cancelled);
        }
        self.specs.lock().unwrap().push(spec.clone());
        (self.handler)(spec)
    }
}

fn client_policy(stop_root: &Path) -> BrokerPolicy {
    BrokerPolicy {
        require_windows: false,
        require_gui_pe: true,
        require_trusted_location: false,
        require_user_identity: true,
        reparse_stop_root: Some(stop_root.to_path_buf()),
        request_timeout: std::time::Duration::from_secs(10),
        poll_interval: std::time::Duration::from_millis(5),
        max_poll_duration: std::time::Duration::from_millis(200),
        request_ttl_secs: 300,
    }
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> &'a str {
    let idx = args.iter().position(|a| a == flag).unwrap();
    &args[idx + 1]
}

fn write_adb_forwarder_pending(
    adb_root: &Path,
    token: &str,
    action: &str,
    action_id: &str,
    created: Timestamp,
    expires: Timestamp,
    rules: &[PortProxyRule],
    preconditions: &[Value],
) -> (PathBuf, String) {
    let dir = adb_root.join("broker-requests");
    fs::create_dir_all(&dir).unwrap();
    // The transitional forwarder serialized the fields in declaration order.
    // A JSON Value object can sort keys differently from that wire format.
    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct LegacyPrecondition {
        listen_address: String,
        listen_port: u16,
        exists: bool,
        connect_address: String,
        connect_port: u16,
    }
    let typed: Vec<LegacyPrecondition> =
        serde_json::from_value(Value::Array(preconditions.to_vec())).unwrap();
    let pre_hash = sha256_bytes(&serde_json::to_vec(&typed).unwrap());
    let body = json!({
        "schemaVersion": 2,
        "token": token,
        "moduleId": "adb-forwarder",
        "action": action,
        "actionId": action_id,
        "createdAt": created.to_rfc3339(),
        "expiresAt": expires.to_rfc3339(),
        "scope": "127.0.0.1:65421->127.0.0.1:65422",
        "reason": "ADB remote endpoint forwarding",
        "partialFailurePolicy": "rollback-applied-rules",
        "rules": rules.iter().map(|r| json!({
            "listenAddress": r.listen_address,
            "listenPort": r.listen_port,
            "connectAddress": r.connect_address,
            "connectPort": r.connect_port
        })).collect::<Vec<_>>(),
        "preconditions": preconditions,
        "preStateSha256": pre_hash,
        "broker": {
            "name": "MyPowerTools.ElevatedBroker",
            "privilegedBroker": "mpt-broker.exe",
            "delivery": "host-broker-request"
        }
    });
    let bytes = serde_json::to_vec_pretty(&body).unwrap();
    let digest = sha256_bytes(&bytes);
    let path = dir.join(format!("{token}.json"));
    fs::write(&path, &bytes).unwrap();
    (path, digest)
}

#[test]
fn broker_client_portproxy_stage_execute_noop_and_redacted_audit() {
    let dir = temp_dir("client-pp");
    let (broker_path, _hash) = fake_gui_broker_exe(&dir);
    let req_dir = dir.join("requests");
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let clock = Arc::new(FixedClock(Mutex::new(now)));
    let identity = Arc::new(FakeIdentity {
        sid: "S-1-5-21-100-200-300-1001".to_owned(),
        fail_verify: AtomicBool::new(false),
    });
    let next_exit = Arc::new(Mutex::new(0i32));
    let exit_ref = Arc::clone(&next_exit);
    let launcher = Arc::new(FakeLauncher {
        specs: Mutex::new(Vec::new()),
        handler: Box::new(move |_| Ok(*exit_ref.lock().unwrap())),
    });

    let client = BrokerClient::new(
        broker_path,
        req_dir,
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity,
        clock,
    );

    let req = AdbPortProxyRequest {
        action: AdbPortProxyAction::Ensure,
        rules: vec![rule(65421, 65422)],
        current_rules: vec![],
        reason: "apply with password=hunter2 Authorization: Bearer supersecret token=abcdef123456"
            .to_owned(),
    };
    let staged = client.stage_portproxy(&req).unwrap();
    assert!(staged.request_path.is_file());
    assert_eq!(
        client.execute_staged_portproxy(&staged, None).unwrap(),
        AdbPortProxyOutcome::Applied
    );
    assert!(!staged.request_path.exists());

    // Exit code 10 maps to Noop.
    *next_exit.lock().unwrap() = 10;
    assert_eq!(
        client.execute_portproxy(&req, None).unwrap(),
        AdbPortProxyOutcome::Noop
    );
    assert_eq!(launcher.specs.lock().unwrap().len(), 2);
    assert_eq!(launcher.specs.lock().unwrap()[0].args[0], "portproxy");
    assert_eq!(launcher.specs.lock().unwrap()[0].args[1], "execute-request");

    let audit_text = fs::read_to_string(audit.path()).unwrap();
    assert!(audit_text.contains("\"staged\""));
    assert!(audit_text.contains("\"launched\""));
    assert!(audit_text.contains("\"succeeded\""));
    assert!(audit_text.contains("\"noop\""));
    assert!(!audit_text.contains("hunter2"));
    assert!(!audit_text.contains("supersecret"));
    assert!(!audit_text.contains("abcdef123456"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn broker_client_enforces_gui_pe_identity_expiry_tamper_and_uac_outcomes() {
    let dir = temp_dir("client-guards");
    let console_exe = dir.join("mpt-broker.exe");
    fs::write(&console_exe, make_pe_bytes(3)).unwrap(); // IMAGE_SUBSYSTEM_WINDOWS_CUI
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let clock = Arc::new(FixedClock(Mutex::new(now)));
    let identity = Arc::new(FakeIdentity {
        sid: "S-1-5-21-1-2-3-1001".to_owned(),
        fail_verify: AtomicBool::new(false),
    });
    let outcome_mode = Arc::new(Mutex::new(Err(BrokerLaunchError::UacCancelled)));
    let mode_ref = Arc::clone(&outcome_mode);
    let launcher = Arc::new(FakeLauncher {
        specs: Mutex::new(Vec::new()),
        handler: Box::new(move |_| mode_ref.lock().unwrap().clone()),
    });

    let req = AdbPortProxyRequest {
        action: AdbPortProxyAction::Ensure,
        rules: vec![rule(65421, 65422)],
        current_rules: vec![],
        reason: "guard test".to_owned(),
    };

    // Console PE rejected before launch.
    let bad_client = BrokerClient::new(
        console_exe.clone(),
        dir.join("requests"),
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity.clone(),
        clock.clone(),
    );
    assert!(matches!(
        bad_client.stage_portproxy(&req),
        Err(BrokerClientError::NotGuiExecutable(_))
    ));
    assert_eq!(launcher.specs.lock().unwrap().len(), 0);

    // Replace with valid GUI PE.
    fs::write(&console_exe, make_pe_bytes(2)).unwrap();
    let client = BrokerClient::new(
        console_exe.clone(),
        dir.join("requests"),
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity.clone(),
        clock.clone(),
    );

    // Owner SID mismatch before launch.
    let staged_sid = client.stage_portproxy(&req).unwrap();
    identity.fail_verify.store(true, Ordering::SeqCst);
    assert!(matches!(
        client.execute_staged_portproxy(&staged_sid, None),
        Err(BrokerClientError::IdentityMismatch(_))
    ));
    assert!(!staged_sid.request_path.exists());
    identity.fail_verify.store(false, Ordering::SeqCst);

    // Tampered request on disk rejected before launch.
    let staged_tamper = client.stage_portproxy(&req).unwrap();
    let mut raw = fs::read_to_string(&staged_tamper.request_path).unwrap();
    raw.push(' ');
    fs::write(&staged_tamper.request_path, raw).unwrap();
    assert!(matches!(
        client.execute_staged_portproxy(&staged_tamper, None),
        Err(BrokerClientError::Tampered(_))
    ));

    // Replaced broker binary rejected before launch.
    let staged_bin = client.stage_portproxy(&req).unwrap();
    let mut swapped = make_pe_bytes(2);
    swapped[200] = 0xAA;
    fs::write(&console_exe, &swapped).unwrap();
    assert!(matches!(
        client.execute_staged_portproxy(&staged_bin, None),
        Err(BrokerClientError::Tampered(_))
    ));

    // Expired request rejected before launch.
    let staged_exp = client.stage_portproxy(&req).unwrap();
    *clock.0.lock().unwrap() = now.checked_add_seconds(600).unwrap();
    assert!(matches!(
        client.execute_staged_portproxy(&staged_exp, None),
        Err(BrokerClientError::Expired(_))
    ));
    *clock.0.lock().unwrap() = now;
    assert_eq!(launcher.specs.lock().unwrap().len(), 0);

    // UAC cancel, timeout, and cancel token are mapped and audited cleanly.
    assert_eq!(
        client.execute_portproxy(&req, None),
        Err(BrokerClientError::UacCancelled)
    );
    *outcome_mode.lock().unwrap() = Err(BrokerLaunchError::TimedOut);
    assert_eq!(
        client.execute_portproxy(&req, None),
        Err(BrokerClientError::TimedOut)
    );
    let cancel_flag = AtomicBool::new(true);
    assert_eq!(
        client.execute_portproxy(&req, Some(&cancel_flag)),
        Err(BrokerClientError::Cancelled)
    );

    let audit_text = fs::read_to_string(audit.path()).unwrap();
    assert!(audit_text.contains("\"uac-cancelled\""));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn broker_client_translates_verified_adb_forwarder_pending_request() {
    let dir = temp_dir("client-adb-pending");
    let (broker_path, _hash) = fake_gui_broker_exe(&dir);
    let adb_root = dir.join("adb-data");
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let expires = now.checked_add_seconds(300).unwrap();
    let clock = Arc::new(FixedClock(Mutex::new(now)));
    let identity = Arc::new(FakeIdentity {
        sid: "S-1-5-21-1-2-3-1001".to_owned(),
        fail_verify: AtomicBool::new(false),
    });
    let launcher = Arc::new(FakeLauncher {
        specs: Mutex::new(Vec::new()),
        handler: Box::new(|_| Ok(0)),
    });
    let client = BrokerClient::new(
        broker_path,
        dir.join("requests"),
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity,
        clock,
    );

    let token = random_hex_token(16).unwrap();
    let rules = vec![rule(65421, 65422)];
    let preconditions = vec![json!({
        "listenAddress": "127.0.0.1",
        "listenPort": 65421,
        "exists": false,
        "connectAddress": "",
        "connectPort": 0
    })];
    let (pending_path, file_hash) = write_adb_forwarder_pending(
        &adb_root,
        &token,
        "Ensure",
        "network.portproxy.apply",
        now,
        expires,
        &rules,
        &preconditions,
    );

    // Valid Ensure succeeds and writes a canonical mpt-broker request.
    assert_eq!(
        client
            .execute_adb_forwarder_pending(&pending_path, &adb_root, Some(&file_hash), &[], None)
            .unwrap(),
        AdbPortProxyOutcome::Applied
    );

    // Wrong file digest fails closed.
    assert!(matches!(
        AdbForwarderPendingRequest::load_and_verify(
            &pending_path,
            &adb_root,
            Some(&"0".repeat(64)),
            now,
            Some(&dir),
        ),
        Err(BrokerClientError::Tampered(_))
    ));

    // Drifted live portproxy state fails closed.
    let loaded = AdbForwarderPendingRequest::load_and_verify(
        &pending_path,
        &adb_root,
        Some(&file_hash),
        now,
        Some(&dir),
    )
    .unwrap();
    assert!(matches!(
        loaded.to_portproxy_request(&[rule(65421, 65999)]),
        Err(BrokerClientError::Tampered(_))
    ));

    // Wrong actionId fails closed.
    let bad_tok = random_hex_token(16).unwrap();
    let (bad_path, _) = write_adb_forwarder_pending(
        &adb_root,
        &bad_tok,
        "Remove",
        "network.portproxy.apply",
        now,
        expires,
        &rules,
        &preconditions,
    );
    assert!(matches!(
        AdbForwarderPendingRequest::load_and_verify(&bad_path, &adb_root, None, now, Some(&dir)),
        Err(BrokerClientError::InvalidRequest(_))
    ));

    // > 4 rules fails closed.
    let five_rules = vec![
        rule(10001, 20001),
        rule(10002, 20002),
        rule(10003, 20003),
        rule(10004, 20004),
        rule(10005, 20005),
    ];
    let five_pre: Vec<Value> = five_rules
        .iter()
        .map(|r| {
            json!({
                "listenAddress": r.listen_address,
                "listenPort": r.listen_port,
                "exists": false,
                "connectAddress": "",
                "connectPort": 0
            })
        })
        .collect();
    let five_tok = random_hex_token(16).unwrap();
    let (five_path, _) = write_adb_forwarder_pending(
        &adb_root,
        &five_tok,
        "Ensure",
        "network.portproxy.apply",
        now,
        expires,
        &five_rules,
        &five_pre,
    );
    assert!(matches!(
        AdbForwarderPendingRequest::load_and_verify(&five_path, &adb_root, None, now, Some(&dir)),
        Err(BrokerClientError::InvalidRequest(_))
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn broker_client_nssm_typed_operations_and_result_polling_guards() {
    let dir = temp_dir("client-nssm");
    let (broker_path, _hash) = fake_gui_broker_exe(&dir);
    let nssm_exe = dir.join("nssm-manager.exe");
    fs::write(&nssm_exe, make_pe_bytes(2)).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let clock = Arc::new(FixedClock(Mutex::new(now)));
    let identity = Arc::new(FakeIdentity {
        sid: "S-1-5-21-1-2-3-1001".to_owned(),
        fail_verify: AtomicBool::new(false),
    });
    let fail_remote = Arc::new(AtomicBool::new(false));
    let fail_ref = Arc::clone(&fail_remote);
    let launcher = Arc::new(FakeLauncher {
        specs: Mutex::new(Vec::new()),
        handler: Box::new(move |spec| {
            let req_path = Path::new(arg_value(&spec.args, "--request-file"));
            let tok = arg_value(&spec.args, "--token");
            let dig = arg_value(&spec.args, "--digest");
            let res_path = req_path.parent().unwrap().join(format!("{tok}.result.json"));
            if fail_ref.load(Ordering::SeqCst) {
                write_result(
                    &res_path,
                    tok,
                    dig,
                    false,
                    "Access denied.",
                    json!({
                        "exceptionType": "System.ComponentModel.Win32Exception",
                        "nativeErrorCode": 5
                    }),
                )
                .unwrap();
                return Ok(5);
            }
            write_result(&res_path, tok, dig, true, "ok", json!({ "status": "ok" })).unwrap();
            Ok(0)
        }),
    });
    let client = BrokerClient::new(
        broker_path,
        dir.join("requests"),
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity.clone(),
        clock,
    );

    let cfg: NssmServiceConfiguration =
        serde_json::from_value(json!({ "name": "mpt-svc" })).unwrap();
    let ops = vec![
        NssmOperation::Install {
            configuration: cfg.clone(),
            executable_path: nssm_exe.clone(),
        },
        NssmOperation::Apply {
            configuration: cfg,
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::Remove {
            service_name: "mpt-svc".to_owned(),
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::Control {
            service_name: "mpt-svc".to_owned(),
            action: NssmControlAction::Restart,
            start_arguments: Some(vec!["--flag".to_owned()]),
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::Migrate {
            service_name: "mpt-svc".to_owned(),
            executable_path: nssm_exe,
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::RegistrySet {
            service_name: "mpt-svc".to_owned(),
            parameter: "AppParameters".to_owned(),
            subparameter: None,
            values: vec!["--port".to_owned(), "8080".to_owned()],
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::RegistryReset {
            service_name: "mpt-svc".to_owned(),
            parameter: "AppThrottle".to_owned(),
            subparameter: None,
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::ImagePath {
            service_name: "mpt-svc".to_owned(),
            image_path: "C:/Program Files/MyPowerTools/nssm-manager.exe".to_owned(),
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
        NssmOperation::Rollback {
            service_name: "mpt-svc".to_owned(),
            expected_image_path: "C:/orig/svc.exe".to_owned(),
        },
    ];
    for op in ops {
        let req = NssmRequest {
            operation: op,
            password_pipe: None,
            reason: "typed nssm op".to_owned(),
        };
        assert_eq!(client.execute_nssm(&req, None).unwrap()["status"], "ok");
    }

    // Remote failure envelope surfaces RemoteNssm with nativeErrorCode.
    fail_remote.store(true, Ordering::SeqCst);
    let err = client
        .execute_nssm(
            &NssmRequest {
                operation: NssmOperation::Control {
                    service_name: "mpt-svc".to_owned(),
                    action: NssmControlAction::Stop,
                    start_arguments: None,
                    expected_image_path: "C:/orig/svc.exe".to_owned(),
                },
                password_pipe: None,
                reason: "remote fail".to_owned(),
            },
            None,
        )
        .unwrap_err();
    assert!(matches!(err, BrokerClientError::RemoteNssm(exc) if exc.native_error_code == Some(5)));

    // Pre-launch rejections: invalid service name, unknown param, Name set, ImagePath reset,
    // passwordPipe on non-ObjectName, and custom ObjectName without passwordPipe.
    let bad_reqs = vec![
        NssmRequest {
            operation: NssmOperation::Remove {
                service_name: "bad/svc".to_owned(),
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: None,
            reason: String::new(),
        },
        NssmRequest {
            operation: NssmOperation::RegistrySet {
                service_name: "mpt-svc".to_owned(),
                parameter: "NoSuchParam".to_owned(),
                subparameter: None,
                values: vec!["1".to_owned()],
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: None,
            reason: String::new(),
        },
        NssmRequest {
            operation: NssmOperation::RegistrySet {
                service_name: "mpt-svc".to_owned(),
                parameter: "Name".to_owned(),
                subparameter: None,
                values: vec!["x".to_owned()],
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: None,
            reason: String::new(),
        },
        NssmRequest {
            operation: NssmOperation::RegistryReset {
                service_name: "mpt-svc".to_owned(),
                parameter: "ImagePath".to_owned(),
                subparameter: None,
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: None,
            reason: String::new(),
        },
        NssmRequest {
            operation: NssmOperation::RegistrySet {
                service_name: "mpt-svc".to_owned(),
                parameter: "AppParameters".to_owned(),
                subparameter: None,
                values: vec!["x".to_owned()],
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: Some("mpt-nssm-secret-0123456789abcdef".to_owned()),
            reason: String::new(),
        },
        NssmRequest {
            operation: NssmOperation::RegistrySet {
                service_name: "mpt-svc".to_owned(),
                parameter: "ObjectName".to_owned(),
                subparameter: Some(r"DOMAIN\svcuser".to_owned()),
                values: vec![String::new()],
                expected_image_path: "C:/a.exe".to_owned(),
            },
            password_pipe: None,
            reason: String::new(),
        },
    ];
    let launches_before = launcher.specs.lock().unwrap().len();
    for bad in bad_reqs {
        assert!(matches!(
            client.execute_nssm(&bad, None),
            Err(BrokerClientError::InvalidRequest(_))
        ));
    }
    assert_eq!(launcher.specs.lock().unwrap().len(), launches_before);

    // poll_authenticated_result_json rejects swapped digest and malformed JSON.
    let res_path = dir.join("swapped.result.json");
    let tok = random_hex_token(16).unwrap();
    let dig = "a".repeat(64);
    write_result(&res_path, &tok, &dig, true, "ok", json!({})).unwrap();
    assert!(matches!(
        poll_authenticated_result_json(
            &res_path,
            &tok,
            &"b".repeat(64),
            4096,
            12,
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(5),
            Some(&dir),
            None,
            Some("S-1-5-21-1-2-3-1001"),
            identity.as_ref(),
        ),
        Err(BrokerClientError::InvalidResult(_))
    ));
    fs::write(&res_path, b"{").unwrap();
    assert!(matches!(
        poll_authenticated_result_json(
            &res_path,
            &tok,
            &dig,
            4096,
            12,
            std::time::Duration::from_millis(50),
            std::time::Duration::from_millis(5),
            Some(&dir),
            None,
            None,
            identity.as_ref(),
        ),
        Err(BrokerClientError::InvalidResult(_))
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn broker_client_cleaner_remap_and_file_handle_typed_requests() {
    let dir = temp_dir("client-other");
    let (broker_path, _hash) = fake_gui_broker_exe(&dir);
    let remap_host = dir.join(HOST_FILE_NAME);
    fs::write(&remap_host, make_pe_bytes(2)).unwrap();
    let state_dir = dir.join("cleaner-state");
    fs::create_dir_all(&state_dir).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();
    let clock = Arc::new(FixedClock(Mutex::new(now)));
    let identity = Arc::new(FakeIdentity {
        sid: "S-1-5-21-1-2-3-1001".to_owned(),
        fail_verify: AtomicBool::new(false),
    });
    let plan_id = "1".repeat(32);
    let plan_ref = plan_id.clone();
    let now_rfc = now.to_rfc3339();
    let diag_dir = dir.clone();
    let diag_audit = AuditLog::new(dir.join("diag-audit.jsonl"), None).unwrap();
    let launcher = Arc::new(FakeLauncher {
        specs: Mutex::new(Vec::new()),
        handler: Box::new(move |spec| {
            let route = (spec.args[0].as_str(), spec.args[1].as_str());
            match route {
                ("cleanup", "local-lag-cleaner") => {
                    let req_path = Path::new(arg_value(&spec.args, "--request-file"));
                    let tok = arg_value(&spec.args, "--token");
                    let dig = arg_value(&spec.args, "--digest");
                    let res_path = req_path.parent().unwrap().join(format!("{tok}.result.json"));
                    let envelope = json!({
                        "schemaVersion": 1,
                        "token": tok,
                        "requestDigest": dig,
                        "result": {
                            "planId": plan_ref,
                            "action": "windows-search",
                            "succeeded": true,
                            "completedAtUtc": now_rfc,
                            "items": [{
                                "target": "Windows Search",
                                "succeeded": true,
                                "message": "restarted"
                            }]
                        }
                    });
                    fs::write(&res_path, serde_json::to_vec(&envelope).unwrap()).unwrap();
                }
                ("diagnostics", "file-handles") => {
                    let req_path = Path::new(arg_value(&spec.args, "--request-file"));
                    let probe = Arc::new(FakeHandleProbe {
                        result: HandleProbeOutput {
                            total_file_handles: 100,
                            requested_samples: 10,
                            attempted_samples: 10,
                            duplicated_samples: 10,
                            resolved_path_samples: 2,
                            debug_privilege_enabled: true,
                            requires_kernel_driver: false,
                            native_error_code: 0,
                            summary: "sampled".to_owned(),
                            groups: vec![mpt_broker::file_handles::PathGroupResult {
                                path_group: "\\Device\\HarddiskVolume1\\Temp".to_owned(),
                                file_kind: "Disk".to_owned(),
                                sample_count: 2,
                                sample_share_percent: 100.0,
                                examples: vec!["\\Device\\HarddiskVolume1\\Temp\\a.bin".to_owned()],
                            }],
                            filter_instances: vec![],
                        },
                    });
                    let ctx = SystemFileHandleExecutionContext {
                        probe,
                        broker_executable_path: spec.executable.clone(),
                        request_directory: req_path.parent().unwrap().to_path_buf(),
                        now,
                        require_windows: false,
                        use_named_semaphore: false,
                        reparse_stop_root: Some(diag_dir.clone()),
                    };
                    return Ok(SystemFileHandleDiagnosticExecutor::execute(
                        &spec.args[2..],
                        &diag_audit,
                        &ctx,
                    ));
                }
                _ => {}
            }
            Ok(0)
        }),
    });
    let client = BrokerClient::new(
        broker_path,
        dir.join("requests"),
        &audit,
        client_policy(&dir),
        launcher.clone(),
        identity,
        clock,
    );

    // Cleaner rejects missing consent and RemoteDesktop without allow_disconnect.
    assert!(matches!(
        client.execute_cleaner_restart(
            &CleanerRestartRequest {
                state_directory: state_dir.clone(),
                plan_id: plan_id.clone(),
                action: CleanerServiceAction::RemoteDesktop,
                confirmation_token: "ABCD1234".to_owned(),
                allow_disconnect: false,
                allow_service_restart: true,
                reason: "rdp".to_owned(),
            },
            None
        ),
        Err(BrokerClientError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.execute_cleaner_restart(
            &CleanerRestartRequest {
                state_directory: state_dir.clone(),
                plan_id: plan_id.clone(),
                action: CleanerServiceAction::WindowsSearch,
                confirmation_token: "ABCD1234".to_owned(),
                allow_disconnect: false,
                allow_service_restart: false,
                reason: "no consent".to_owned(),
            },
            None
        ),
        Err(BrokerClientError::InvalidRequest(_))
    ));
    let clean_res = client
        .execute_cleaner_restart(
            &CleanerRestartRequest {
                state_directory: state_dir,
                plan_id: plan_id.clone(),
                action: CleanerServiceAction::WindowsSearch,
                confirmation_token: "ABCD1234".to_owned(),
                allow_disconnect: false,
                allow_service_restart: true,
                reason: "restart WSearch".to_owned(),
            },
            None,
        )
        .unwrap();
    assert!(clean_res.succeeded);
    assert_eq!(clean_res.plan_id, plan_id);

    // Remap install/uninstall validation and execution.
    let bad_host = dir.join("not-host.exe");
    fs::write(&bad_host, b"MZ").unwrap();
    assert!(matches!(
        client.execute_remap_registration(
            &RemapRegistrationRequest::Install {
                data_root: dir.join("data"),
                source_path: bad_host,
                reason: "bad".to_owned(),
            },
            None
        ),
        Err(BrokerClientError::InvalidRequest(_))
    ));
    client
        .execute_remap_registration(
            &RemapRegistrationRequest::Install {
                data_root: dir.join("data"),
                source_path: remap_host,
                reason: "install remap".to_owned(),
            },
            None,
        )
        .unwrap();
    client
        .execute_remap_registration(
            &RemapRegistrationRequest::Uninstall {
                data_root: dir.join("data"),
                reason: "uninstall remap".to_owned(),
            },
            None,
        )
        .unwrap();

    // File handle diagnostic bounds & authenticated envelope.
    assert!(matches!(
        client.execute_file_handle_diagnostic(
            &FileHandleDiagnosticRequest {
                file_type_index: 0,
                expected_file_handles: 100,
                maximum_samples: 10,
                reason: "bad".to_owned(),
            },
            None
        ),
        Err(BrokerClientError::InvalidRequest(_))
    ));
    let diag = client
        .execute_file_handle_diagnostic(
            &FileHandleDiagnosticRequest {
                file_type_index: 37,
                expected_file_handles: 100,
                maximum_samples: 10,
                reason: "sample handles".to_owned(),
            },
            None,
        )
        .unwrap();
    assert_eq!(diag.attribution.total_file_handles, 100);
    assert_eq!(diag.path_groups.len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn nssm_settings_edge_behaviors_and_dump_redaction() {
    // nssm_core_quote cmd escaping parity.
    assert_eq!(nssm_core_quote(""), "\"\"");
    assert_eq!(nssm_core_quote("plain"), "plain");
    assert_eq!(nssm_core_quote("a b"), "\"a b\"");
    assert_eq!(nssm_core_quote("a&b"), "^\"a^&b^\"");
    assert_eq!(nssm_core_quote("a\"b"), "^\"a^\\^\"b^\"");
    assert_eq!(nssm_core_quote(r"C:\dir\"), r"C:\dir\");
    assert_eq!(nssm_core_quote(r"C:\my dir\"), r#""C:\my dir\\""#);

    // parse_nssm_number base-0 parity.
    assert_eq!(parse_nssm_number("0"), Some(0));
    assert_eq!(parse_nssm_number(" 42"), Some(42));
    assert_eq!(parse_nssm_number("0xFF"), Some(255));
    assert_eq!(parse_nssm_number("010"), Some(8));
    assert_eq!(parse_nssm_number("-1"), Some(u32::MAX));
    assert_eq!(parse_nssm_number("08"), None);
    assert_eq!(parse_nssm_number("0x"), None);
    assert_eq!(parse_nssm_number("12abc"), None);
    assert_eq!(parse_nssm_number(""), None);

    // Defaults.
    assert_eq!(default_dword_for("AppKillProcessTree"), Some(1));
    assert_eq!(default_dword_for("AppThrottle"), Some(1500));
    assert_eq!(default_dword_for("AppStdoutShareMode"), Some(3));
    assert_eq!(default_string_for("AppExit"), Some("Restart"));
    assert_eq!(default_string_for("AppStdout"), None);

    // Double-NUL round-trip.
    let entries = vec!["A=1".to_owned(), "B=2".to_owned()];
    let block = format_double_null(&format!("{}\0{}\0\0", entries[0], entries[1]));
    assert_eq!(block, "A=1\r\nB=2");
    assert_eq!(unformat_double_null_entries(&block), entries);

    // Environment `:`/`+`/`-` protocol.
    let env0 = apply_env_protocol(&[], Some(":FOO=1\r\nBAR=2")).unwrap().unwrap();
    assert_eq!(env0, vec!["FOO=1", "BAR=2"]);
    let env1 = apply_env_protocol(&env0, Some("+foo=9\r\nBAZ=3")).unwrap().unwrap();
    assert_eq!(env1, vec!["foo=9", "BAR=2", "BAZ=3"]);
    let env2 = apply_env_protocol(&env1, Some("-BAR")).unwrap().unwrap();
    assert_eq!(env2, vec!["foo=9", "BAZ=3"]);
    assert_eq!(apply_env_protocol(&env2, Some("")).unwrap(), None);
    assert!(apply_env_protocol(&env2, Some("MISSING_EQUALS")).is_err());
    assert!(apply_env_protocol(&env2, Some("-=bad")).is_err());

    // Dependency `:`/`+`/`-` protocol (groups normalized with single `+`).
    let g0 = apply_dependency_protocol(&[], Some(":Alpha\r\n+Beta"), true).unwrap();
    assert_eq!(g0, vec!["+Alpha", "+Beta"]);
    let g1 = apply_dependency_protocol(&g0, Some("+Gamma"), true).unwrap();
    assert_eq!(g1, vec!["+Alpha", "+Beta", "+Gamma"]);
    let g2 = apply_dependency_protocol(&g1, Some("-Alpha"), true).unwrap();
    assert_eq!(g2, vec!["+Beta", "+Gamma"]);
    let s0 = apply_dependency_protocol(&[], Some(":LanmanServer"), false).unwrap();
    assert_eq!(s0, vec!["LanmanServer"]);

    // Affinity & accounts & hooks.
    assert_eq!(affinity_string_to_mask("0,1,2,4").unwrap(), 0b10111);
    assert_eq!(affinity_mask_to_string(0b10111).as_deref(), Some("0-2,4"));
    assert_eq!(affinity_mask_to_string(0b11).as_deref(), Some("0,1"));
    assert_eq!(canonicalize_affinity_spec("All").unwrap(), None);
    assert_eq!(canonicalize_affinity_spec("Default").unwrap(), None);
    assert_eq!(canonicalize_affinity_spec("*").unwrap(), None);
    assert!(canonicalize_affinity_spec("64").is_err());
    assert!(canonicalize_affinity_spec("3-1").is_err());
    assert!(canonicalize_affinity_spec("0-").is_err());
    assert!(canonicalize_affinity_spec("0,,1").is_err());
    assert_eq!(validate_exit_subparameter(Some("Default")).unwrap(), None);
    assert_eq!(validate_exit_subparameter(Some("2")).unwrap().as_deref(), Some("2"));
    assert!(validate_exit_subparameter(Some("nope")).is_err());
    assert!(split_hook_name("Start/Pre").is_some());
    assert!(split_hook_name("Exit/Pre").is_none());
    assert_eq!(well_known_account_name(r"NT AUTHORITY\SYSTEM"), Some("LocalSystem"));
    assert!(is_virtual_account("my-svc", r"NT SERVICE\my-svc"));
    assert!(!is_virtual_account("my-svc", r"NT SERVICE\other-svc"));
    assert!(!account_requires_password("my-svc", r"NT SERVICE\my-svc"));
    assert!(account_requires_password("my-svc", r"DOMAIN\user"));
    assert!(account_requires_password("my-svc", r"NT AUTHORITY\AnonymousLogon"));

    // format_nssm_dump_lines parity & redaction.
    let data = NssmDumpServiceData {
        application: r"C:\Program Files\App\app.exe".to_owned(),
        app_parameters: "--x=a&b".to_owned(),
        default_exit_action: "Restart".to_owned(),
        exit_code_actions: vec![
            ("0".to_owned(), "Exit".to_owned()),
            ("bad".to_owned(), "Ignore".to_owned()),
        ],
        hooks: vec![
            ("Stop".to_owned(), "Pre".to_owned(), "stop.cmd".to_owned()),
            ("Stop".to_owned(), "Post".to_owned(), "invalid.cmd".to_owned()),
            ("Start".to_owned(), "Pre".to_owned(), "start.cmd".to_owned()),
        ],
        affinity: "0,1,2,4".to_owned(),
        app_environment: vec!["A=1".to_owned(), "B=2".to_owned()],
        priority: "NORMAL_PRIORITY_CLASS".to_owned(),
        kill_process_tree: 1,
        throttle: 1500,
        object_name: r"DOMAIN\svc".to_owned(),
        ..Default::default()
    };
    let lines = format_nssm_dump_lines("nssm.exe", "target-svc", &data);
    let joined = lines.join("\n");
    assert!(joined.starts_with("nssm.exe install target-svc \"C:\\Program Files\\App\\app.exe\""));
    assert!(!joined.contains(" set target-svc Application "));
    assert!(!joined.contains(" set target-svc ImagePath "));
    assert!(!joined.contains(" set target-svc Name "));
    assert!(joined.contains("AppParameters ^\"--x=a^&b^\""));
    assert!(joined.contains("AppExit 0 Exit"));
    assert!(!joined.contains("AppExit bad"));
    assert!(!joined.contains("AppExit Default"));
    assert!(!joined.contains("AppPriority"));
    assert!(!joined.contains("AppThrottle"));
    assert!(!joined.contains("AppKillProcessTree"));
    assert!(joined.contains("AppAffinity 0-2,4"));
    assert!(joined.contains("AppEnvironment :A=1"));
    assert!(joined.contains("AppEnvironment +B=2"));
    assert!(joined.contains("ObjectName DOMAIN\\svc \"****\""));
    // Stop supports only Pre. The invalid Post entry must not reach the dump.
    assert!(!joined.contains("Stop/Post") && !joined.contains("invalid.cmd"));
    let start_pos = lines.iter().position(|l| l.contains("Start/Pre")).unwrap();
    let stop_pos = lines.iter().position(|l| l.contains("Stop/Pre")).unwrap();
    assert!(start_pos < stop_pos);

    // Virtual account rewritten to target service name; native-only omits App* lines.
    let native_data = NssmDumpServiceData {
        application: "svc.exe".to_owned(),
        app_parameters: "--ignored".to_owned(),
        object_name: r"NT Service\old-svc".to_owned(),
        is_native_only: true,
        ..Default::default()
    };
    let native_lines = format_nssm_dump_lines("nssm.exe", "new-svc", &native_data).join("\n");
    assert!(!native_lines.contains("AppParameters"));
    assert!(native_lines.contains(r#"ObjectName "NT Service\new-svc""#));
}

struct RejectImagePathBackend(FakeNssmBackend);

impl NssmServiceBackend for RejectImagePathBackend {
    fn service_exists(&self, s: &str) -> bool {
        self.0.service_exists(s)
    }
    fn read_image_path(&self, s: &str) -> Result<String, NssmExecError> {
        self.0.read_image_path(s)
    }
    fn query(&self, s: &str) -> Result<NssmServiceSnapshot, NssmExecError> {
        self.0.query(s)
    }
    fn create_event_source(&self, p: &Path) -> Result<(), NssmExecError> {
        self.0.create_event_source(p)
    }
    fn install(
        &self,
        c: &NssmServiceConfiguration,
        p: Option<&ZeroizingSecret>,
        e: &Path,
    ) -> Result<(), NssmExecError> {
        self.0.install(c, p, e)
    }
    fn capture_snapshot(
        &self,
        s: &str,
        st: NssmServiceState,
    ) -> Result<NssmMigrationSnapshot, NssmExecError> {
        self.0.capture_snapshot(s, st)
    }
    fn change(
        &self,
        c: &NssmServiceConfiguration,
        p: Option<&ZeroizingSecret>,
    ) -> Result<(), NssmExecError> {
        self.0.change(c, p)
    }
    fn restore_snapshot(&self, snap: &NssmMigrationSnapshot) -> Result<(), NssmExecError> {
        self.0.restore_snapshot(snap)
    }
    fn delete(&self, s: &str) -> Result<(), NssmExecError> {
        self.0.delete(s)
    }
    fn control(
        &self,
        s: &str,
        a: &str,
        sa: Option<&[String]>,
    ) -> Result<NssmServiceSnapshot, NssmExecError> {
        self.0.control(s, a, sa)
    }
    fn migrate(&self, s: &str, e: &Path) -> Result<(), NssmExecError> {
        self.0.migrate(s, e)
    }
    fn set_registry_parameter(
        &self,
        s: &str,
        p: &str,
        sp: Option<&str>,
        v: Option<&str>,
    ) -> Result<i32, NssmExecError> {
        self.0.set_registry_parameter(s, p, sp, v)
    }
    fn set_object_name_secure(
        &self,
        s: &str,
        sp: Option<&str>,
        pw: &ZeroizingSecret,
    ) -> Result<i32, NssmExecError> {
        self.0.set_object_name_secure(s, sp, pw)
    }
    fn change_image_path(&self, s: &str, img: &str) -> Result<(), NssmExecError> {
        self.0.change_image_path(s, img)
    }
    fn read_password_from_pipe(&self, p: &str) -> Result<ZeroizingSecret, NssmExecError> {
        self.0.read_password_from_pipe(p)
    }
    fn materialize_protected_executable(&self, src: &Path) -> Result<PathBuf, NssmExecError> {
        self.0.materialize_protected_executable(src)
    }
    fn validate_protected_image_path(&self, _raw: &str) -> Result<String, NssmExecError> {
        Err(NssmExecError::unauthorized("ImagePath is outside protected roots."))
    }
    fn migration_snapshot_path(&self, s: &str, create: bool) -> Result<PathBuf, NssmExecError> {
        self.0.migration_snapshot_path(s, create)
    }
}

#[test]
fn second_pass_executor_and_xml_security_regressions() {
    let dir = temp_dir("second-pass");
    let (broker_path, broker_hash) = fake_broker_exe(&dir);
    let req_dir = dir.join("requests");
    fs::create_dir_all(&req_dir).unwrap();
    let audit = AuditLog::new(dir.join("audit.jsonl"), None).unwrap();
    let now = Timestamp::now_utc();

    let inner = FakeNssmBackend::new(&dir);
    inner
        .images
        .lock()
        .unwrap()
        .insert("mpt-test".to_owned(), "C:/orig/service.exe".to_owned());
    let snap_dir = inner.snapshot_dir.clone();
    let backend = Arc::new(RejectImagePathBackend(inner));
    let ctx = NssmExecutionContext {
        backend,
        broker_executable_path: broker_path.clone(),
        request_root: req_dir.clone(),
        verify_owner_sid: false,
        require_windows: false,
        now,
        reparse_stop_root: Some(dir.clone()),
    };

    let run_nssm = |op: &str, args_obj: Value| -> i32 {
        let tok = random_hex_token(16).unwrap();
        let path = req_dir.join(format!("{tok}.json"));
        let body = json!({
            "schemaVersion": 1,
            "token": tok,
            "moduleId": "nssm-manager",
            "operation": op,
            "createdAt": now.to_rfc3339(),
            "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
            "arguments": args_obj,
            "broker": {
                "path": broker_path.to_string_lossy(),
                "sha256": broker_hash
            }
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        let dig = sha256_bytes(&bytes);
        fs::write(&path, &bytes).unwrap();
        let cli = vec![
            "--request-file".to_owned(),
            path.to_string_lossy().into_owned(),
            "--token".to_owned(),
            tok,
            "--digest".to_owned(),
            dig,
            "--broker-sha256".to_owned(),
            broker_hash.clone(),
        ];
        NssmServiceApprovalExecutor::execute(&cli, &audit, &ctx)
    };

    // passwordPipe on non-ObjectName rejected.
    assert_eq!(
        run_nssm(
            "nssm-manager.registry-set",
            json!({
                "serviceName": "mpt-test",
                "parameter": "AppParameters",
                "values": ["--x"],
                "expectedImagePath": "C:/orig/service.exe",
                "passwordPipe": "mpt-nssm-secret-0123456789abcdef"
            })
        ),
        5
    );
    // Unprotected ImagePath via registry-set rejected.
    assert_eq!(
        run_nssm(
            "nssm-manager.registry-set",
            json!({
                "serviceName": "mpt-test",
                "parameter": "ImagePath",
                "values": ["C:/evil/pwn.exe"],
                "expectedImagePath": "C:/orig/service.exe"
            })
        ),
        5
    );
    // Resetting ImagePath or Name rejected.
    assert_eq!(
        run_nssm(
            "nssm-manager.registry-reset",
            json!({
                "serviceName": "mpt-test",
                "parameter": "ImagePath",
                "expectedImagePath": "C:/orig/service.exe"
            })
        ),
        5
    );
    assert_eq!(
        run_nssm(
            "nssm-manager.registry-reset",
            json!({
                "serviceName": "mpt-test",
                "parameter": "Name",
                "expectedImagePath": "C:/orig/service.exe"
            })
        ),
        5
    );
    // Oversized rollback snapshot (> 4 MiB) rejected.
    fs::create_dir_all(&snap_dir).unwrap();
    fs::write(snap_dir.join("mpt-test.json"), vec![b' '; 4 * 1024 * 1024 + 1]).unwrap();
    assert_eq!(
        run_nssm(
            "nssm-manager.rollback",
            json!({
                "serviceName": "mpt-test",
                "expectedImagePath": "C:/orig/service.exe"
            })
        ),
        5
    );

    // lag_cleaner rejects non-boolean allowDisconnect and inverted expiresAt <= createdAt.
    let state_dir = dir.join("lag-state");
    fs::create_dir_all(&state_dir).unwrap();
    let lag_ctx = LocalLagCleanerExecutionContext {
        restarter: Arc::new(FakeRestarter {
            calls: Mutex::new(Vec::new()),
        }),
        broker_executable_path: broker_path.clone(),
        request_directory: req_dir.clone(),
        expected_state_directory: state_dir.clone(),
        is_elevated: true,
        now,
        require_windows: false,
        use_named_semaphore: false,
        reparse_stop_root: Some(dir.clone()),
    };
    let plan_id = "2".repeat(32);
    let plan = json!({
        "planId": plan_id,
        "confirmationToken": "ABCD1234",
        "action": "windows-search",
        "createdAtUtc": now.to_rfc3339(),
        "expiresAtUtc": now.to_rfc3339(),
        "targets": [],
        "scope": "WSearch",
        "impact": "pause",
        "requiresAdministrator": true,
        "mayDisconnectSession": false
    });
    fs::write(
        state_dir.join("pending-cleanup.json"),
        serde_json::to_vec(&plan).unwrap(),
    )
    .unwrap();
    let lag_tok = random_hex_token(16).unwrap();
    let lag_req = req_dir.join(format!("{lag_tok}.json"));
    let lag_body = json!({
        "schemaVersion": 1,
        "token": lag_tok,
        "moduleId": "local-lag-cleaner",
        "action": "service-restart",
        "createdAt": now.to_rfc3339(),
        "expiresAt": now.checked_add_seconds(300).unwrap().to_rfc3339(),
        "stateDirectory": state_dir.to_string_lossy(),
        "planId": plan_id,
        "expectedAction": "WindowsSearch",
        "confirmationToken": "ABCD1234",
        "allowDisconnect": "true",
        "allowServiceRestart": true,
        "broker": {
            "path": broker_path.to_string_lossy(),
            "sha256": broker_hash
        }
    });
    let lag_bytes = serde_json::to_vec(&lag_body).unwrap();
    let lag_dig = sha256_bytes(&lag_bytes);
    fs::write(&lag_req, &lag_bytes).unwrap();
    let lag_args = vec![
        "--request-file".to_owned(),
        lag_req.to_string_lossy().into_owned(),
        "--token".to_owned(),
        lag_tok,
        "--digest".to_owned(),
        lag_dig,
        "--broker-sha256".to_owned(),
        broker_hash,
    ];
    assert_ne!(
        LocalLagCleanerCleanupExecutor::execute(&lag_args, &audit, &lag_ctx),
        0
    );

    // file_handles rejects extra root key and negative sampleSharePercent.
    let fh_tok = random_hex_token(16).unwrap();
    let fh_dig = "c".repeat(64);
    let fh_path = dir.join("fh.json");
    let bad_fh_extra = json!({
        "schemaVersion": 1,
        "token": fh_tok,
        "requestDigest": fh_dig,
        "totalFileHandles": 1,
        "requestedSamples": 1,
        "attemptedSamples": 1,
        "duplicatedSamples": 1,
        "resolvedPathSamples": 1,
        "debugPrivilegeEnabled": true,
        "requiresKernelDriver": false,
        "nativeErrorCode": 0,
        "summary": "s",
        "pathGroups": [],
        "filterInstances": [],
        "unexpected": true
    });
    fs::write(&fh_path, serde_json::to_vec(&bad_fh_extra).unwrap()).unwrap();
    assert!(
        ElevatedFileHandleDiagnosticClient::validate_and_read_result(&fh_path, &fh_tok, &fh_dig)
            .is_err()
    );
    let bad_fh_pct = json!({
        "schemaVersion": 1,
        "token": fh_tok,
        "requestDigest": fh_dig,
        "totalFileHandles": 1,
        "requestedSamples": 1,
        "attemptedSamples": 1,
        "duplicatedSamples": 1,
        "resolvedPathSamples": 1,
        "debugPrivilegeEnabled": true,
        "requiresKernelDriver": false,
        "nativeErrorCode": 0,
        "summary": "s",
        "pathGroups": [{
            "pathGroup": "\\Device\\X",
            "fileKind": "Disk",
            "sampleCount": 1,
            "sampleSharePercent": -1.0,
            "examples": []
        }],
        "filterInstances": []
    });
    fs::write(&fh_path, serde_json::to_vec(&bad_fh_pct).unwrap()).unwrap();
    assert!(
        ElevatedFileHandleDiagnosticClient::validate_and_read_result(&fh_path, &fh_tok, &fh_dig)
            .is_err()
    );

    // task_installer escapes trailing backslash inside XML <Arguments>.
    let xml = build_task_xml(
        "S-1-5-21-1",
        Path::new(r"C:\Program Files\MPT\MyPowerTools.InputRemapHost.exe"),
        Path::new(r"C:\data\"),
    );
    assert!(xml.contains(r"&quot;C:\data\\&quot;"));

    let _ = fs::remove_dir_all(&dir);
}
