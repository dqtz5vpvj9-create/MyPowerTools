//! Deterministic backend, contract, security, and compatibility tests for `mpt-nssm-manager`.
//!
//! Zero live Windows SCM, Registry, Elevated Broker, or home-directory access.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use mpt_nssm_manager::backend::{COMMANDS, ServiceReadBackend, execute_with_backends, run};
use mpt_nssm_manager::broker::{
    BrokerLaunchRequest, BrokerOperationError, BrokerTransport, MAX_RESULT_BYTES,
    PRIVILEGED_OPERATIONS, allowed_arguments, build_request_envelope,
    execute_elevated_with_transport, is_path_inside, is_rust_broker_path, normalize_lexical,
    prepare_configuration_for_broker, read_and_validate_result, requires_elevation,
    validate_arguments, validate_broker_command_line, validate_envelope,
    validate_operation_payload, validate_request_path, write_result_file,
};
use mpt_nssm_manager::crypto::{
    SecretBytes, fixed_time_eq_ascii_fold, is_hex, random_token_32, sha256_file_hex_lower,
    sha256_hex_lower,
};
use mpt_nssm_manager::double_null;
use mpt_nssm_manager::models::{
    NssmExitAction, NssmHook, NssmMigrationSnapshot, NssmRegistryKeySnapshot,
    NssmRegistryValueSnapshot, NssmServiceConfiguration, NssmServiceSnapshot, NssmServiceState,
    NssmStartupType,
};
use mpt_nssm_manager::preview::{
    RISK_CONFIRMATION_FIELDS, approval_key, configuration_diff, requires_risk_confirmation,
    validate_and_preview,
};
use mpt_nssm_manager::settings::{
    ALL_SETTINGS, find_setting, format_affinity_mask, is_valid_hook, parse_affinity_mask,
};
use mpt_nssm_manager::state::{
    list_migration_snapshots, migration_snapshot_path, read_migration_snapshot, root_state,
    write_migration_snapshot_atomic,
};
use mpt_nssm_manager::time_iso::{format_unix_ms_utc, now_unix_ms, parse_iso8601_to_unix_ms};
use mpt_nssm_manager::validation::{
    parse_exit_rules_text, parse_hooks_text, quote_windows_argument,
    reject_plain_password_fields, validate_absolute_executable_path, validate_configuration,
    validate_managed_executable_path, validate_secret_pipe_name, validate_service_name,
    validate_start_arguments,
};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tok = random_token_32().unwrap_or_else(|_| format!("{nanos:032x}"));
        let path = std::env::temp_dir().join(format!("mpt-nssm-test-{prefix}-{tok}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FakeReadBackend {
    services: Vec<NssmServiceSnapshot>,
    configs: Vec<NssmServiceConfiguration>,
    elevated: bool,
    supported: bool,
}

impl ServiceReadBackend for FakeReadBackend {
    fn platform(&self) -> &'static str {
        "windows"
    }
    fn is_supported(&self) -> bool {
        self.supported
    }
    fn is_elevated(&self) -> bool {
        self.elevated
    }
    fn list(&self, include_native: bool) -> Result<Vec<NssmServiceSnapshot>> {
        Ok(self
            .services
            .iter()
            .filter(|s| include_native || s.is_nssm_compatible)
            .cloned()
            .collect())
    }
    fn read_configuration(&self, service_name: &str) -> Result<NssmServiceConfiguration> {
        self.configs
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(service_name))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Service '{service_name}' does not exist."))
    }
    fn read_image_path(&self, service_name: &str) -> Result<String> {
        self.services
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(service_name))
            .map(|s| s.image_path.clone())
            .ok_or_else(|| anyhow::anyhow!("Service '{service_name}' does not exist."))
    }
    fn resolve_managed_executable(&self) -> Result<String> {
        Ok(r"C:\ProgramData\MyPowerTools\bin\nssm-manager\2.24.101\nssm-manager.exe".to_string())
    }
}

struct FakeBrokerTransport {
    broker_path: PathBuf,
    broker_hash: String,
    request_root: PathBuf,
    recorded_requests: Arc<Mutex<Vec<(String, Value, Option<String>)>>>,
    recorded_passwords: Arc<Mutex<Vec<Option<Vec<u8>>>>>,
    response_payload: Value,
    exit_code: i32,
    write_result: bool,
    fail_message: Option<String>,
    native_error: Option<i32>,
}

impl FakeBrokerTransport {
    fn new(temp: &TempDir) -> Self {
        let broker_path = temp.path().join("MyPowerTools.ElevatedBroker.exe");
        fs::write(&broker_path, b"MZ-fake-broker-binary").expect("write fake broker");
        let broker_hash = sha256_file_hex_lower(&broker_path).expect("hash fake broker");
        let request_root = temp.path().join("broker-requests");
        fs::create_dir_all(&request_root).expect("create request root");
        Self {
            broker_path,
            broker_hash,
            request_root,
            recorded_requests: Arc::new(Mutex::new(Vec::new())),
            recorded_passwords: Arc::new(Mutex::new(Vec::new())),
            response_payload: json!({ "ok": true }),
            exit_code: 0,
            write_result: true,
            fail_message: None,
            native_error: None,
        }
    }
}

impl BrokerTransport for FakeBrokerTransport {
    fn prepare(&self) -> Result<(PathBuf, String, PathBuf)> {
        Ok((
            self.broker_path.clone(),
            self.broker_hash.clone(),
            self.request_root.clone(),
        ))
    }

    fn launch_and_wait(
        &self,
        request: &BrokerLaunchRequest,
        password: Option<&SecretBytes>,
        _cancel: CancellationToken,
    ) -> Result<i32> {
        let raw = fs::read(&request.request_path)?;
        let parsed: Value = serde_json::from_slice(&raw)?;
        validate_envelope(
            &parsed,
            &request.token,
            &self.broker_path,
            &self.broker_hash,
            now_unix_ms(),
        )?;
        self.recorded_requests.lock().unwrap().push((
            request.operation.clone(),
            parsed,
            request.password_pipe.clone(),
        ));
        self.recorded_passwords
            .lock()
            .unwrap()
            .push(password.map(|s| s.as_bytes().to_vec()));
        if self.write_result {
            if let Some(msg) = &self.fail_message {
                let mut payload = json!({ "exceptionType": "System.InvalidOperationException" });
                if let Some(code) = self.native_error {
                    payload["nativeErrorCode"] = json!(code);
                }
                write_result_file(
                    &request.result_path,
                    &request.token,
                    &request.digest,
                    false,
                    msg,
                    payload,
                )?;
            } else {
                write_result_file(
                    &request.result_path,
                    &request.token,
                    &request.digest,
                    true,
                    "completed",
                    self.response_payload.clone(),
                )?;
            }
        }
        Ok(self.exit_code)
    }
}

struct BlockingBrokerTransport {
    broker_path: PathBuf,
    broker_hash: String,
    request_root: PathBuf,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl BrokerTransport for BlockingBrokerTransport {
    fn prepare(&self) -> Result<(PathBuf, String, PathBuf)> {
        Ok((
            self.broker_path.clone(),
            self.broker_hash.clone(),
            self.request_root.clone(),
        ))
    }

    fn launch_and_wait(
        &self,
        _request: &BrokerLaunchRequest,
        _password: Option<&SecretBytes>,
        cancel: CancellationToken,
    ) -> Result<i32> {
        self.entered.notify_one();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.release.notify_one();
        Ok(1223)
    }
}

#[test]
fn sha256_matches_nist_vectors_and_fixed_compare() {
    assert_eq!(
        sha256_hex_lower(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex_lower(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex_lower(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
    assert!(fixed_time_eq_ascii_fold("AbCdEf", "abcdef"));
    assert!(!fixed_time_eq_ascii_fold("abcdef", "abcdeg"));
    assert!(is_hex("0123456789abcdefABCDEF0123456789", 32));
    assert!(!is_hex("0123456789abcdefg", 17));
}

#[test]
fn iso8601_roundtrip_and_offsets_and_leap_years() {
    let ts = parse_iso8601_to_unix_ms("2024-02-29T12:34:56.789Z").unwrap();
    assert_eq!(format_unix_ms_utc(ts), "2024-02-29T12:34:56.789Z");

    let with_offset = parse_iso8601_to_unix_ms("2024-02-29T20:34:56.789+08:00").unwrap();
    assert_eq!(ts, with_offset);

    let dotnet_roundtrip = parse_iso8601_to_unix_ms("2026-12-26T04:11:04.1234567Z").unwrap();
    assert_eq!(
        format_unix_ms_utc(dotnet_roundtrip),
        "2026-12-26T04:11:04.123Z"
    );

    assert!(parse_iso8601_to_unix_ms("2023-02-29T00:00:00Z").is_err());
    assert!(parse_iso8601_to_unix_ms("soon").is_err());
}

#[test]
fn settings_table_matches_all_49_upstream_descriptors() {
    let expected = [
        "Application", "AppParameters", "AppDirectory", "AppExit", "AppEvents", "AppAffinity",
        "AppEnvironment", "AppEnvironmentExtra", "AppNoConsole", "AppPriority", "AppRestartDelay",
        "AppStdin", "AppStdinShareMode", "AppStdinCreationDisposition", "AppStdinFlagsAndAttributes",
        "AppStdout", "AppStdoutShareMode", "AppStdoutCreationDisposition", "AppStdoutFlagsAndAttributes",
        "AppStdoutCopyAndTruncate", "AppStderr", "AppStderrShareMode", "AppStderrCreationDisposition",
        "AppStderrFlagsAndAttributes", "AppStderrCopyAndTruncate", "AppStopMethodSkip", "AppStopMethodConsole",
        "AppStopMethodWindow", "AppStopMethodThreads", "AppKillProcessTree", "AppThrottle", "AppRedirectHook",
        "AppRotateFiles", "AppRotateOnline", "AppRotateSeconds", "AppRotateBytes", "AppRotateBytesHigh",
        "AppRotateDelay", "AppTimestampLog", "DependOnGroup", "DependOnService", "Description", "DisplayName",
        "Environment", "ImagePath", "ObjectName", "Name", "Start", "Type",
    ];
    assert_eq!(ALL_SETTINGS.len(), 49);
    let actual: BTreeSet<&str> = ALL_SETTINGS.iter().map(|s| s.name).collect();
    let wanted: BTreeSet<&str> = expected.into_iter().collect();
    assert_eq!(actual, wanted);
    assert_eq!(find_setting("approtateonline").unwrap().name, "AppRotateOnline");
    assert!(find_setting("AppUnknown").is_none());
    assert!(find_setting("DisplayName").unwrap().native);
    assert!(find_setting("ObjectName").unwrap().native);
    assert!(find_setting("Start").unwrap().native);
    assert!(find_setting("Type").unwrap().native);
    assert!(!find_setting("Application").unwrap().native);
}

#[test]
fn models_serialize_dotnet_compatible_numeric_enums_and_defaults() {
    let cfg = NssmServiceConfiguration::default();
    assert_eq!(cfg.throttle_delay_milliseconds, 1500);
    assert_eq!(cfg.stop_method_console_milliseconds, 1500);
    assert_eq!(cfg.stop_method_window_milliseconds, 1500);
    assert_eq!(cfg.stop_method_threads_milliseconds, 1500);
    assert!(cfg.kill_process_tree);
    assert_eq!(cfg.default_exit_action, NssmExitAction::Restart);
    assert_eq!(cfg.priority, "NORMAL_PRIORITY_CLASS");
    assert_eq!(cfg.affinity, "All");
    assert_eq!(cfg.app_stdin_share_mode, 2);

    let json = serde_json::to_value(&cfg).unwrap();
    assert_eq!(json["startupType"], 0);
    assert_eq!(json["defaultExitAction"], 0);
    assert!(json.get("servicePassword").is_none());
    assert!(json.get("password").is_none());

    // Deserializing accepts both integer ordinals and string names.
    let from_str: NssmServiceConfiguration = serde_json::from_value(json!({
        "name": "svc",
        "application": "C:\\app.exe",
        "startupType": "DelayedAutomatic",
        "defaultExitAction": "Suicide"
    }))
    .unwrap();
    assert_eq!(from_str.startup_type, NssmStartupType::DelayedAutomatic);
    assert_eq!(from_str.default_exit_action, NssmExitAction::Suicide);

    let snap = NssmServiceSnapshot {
        name: "svc".to_string(),
        display_name: "Svc".to_string(),
        description: "".to_string(),
        application: "C:\\app.exe".to_string(),
        image_path: "C:\\nssm.exe".to_string(),
        state: NssmServiceState::Running,
        startup_type: NssmStartupType::Manual,
        process_id: 99,
        is_nssm_compatible: true,
        is_managed_by_c_sharp: true,
    };
    let snap_json = serde_json::to_value(&snap).unwrap();
    assert_eq!(snap_json["state"], 4);
    assert_eq!(snap_json["startupType"], 2);
}

#[test]
fn affinity_hooks_service_name_validation_and_quoting() {
    assert_eq!(parse_affinity_mask("").unwrap(), 0);
    assert_eq!(parse_affinity_mask("All").unwrap(), 0);
    assert_eq!(parse_affinity_mask("Default").unwrap(), 0);
    assert_eq!(parse_affinity_mask("*").unwrap(), 0);
    assert_eq!(parse_affinity_mask("0").unwrap(), 1);
    assert_eq!(parse_affinity_mask("0-3").unwrap(), 15);
    assert_eq!(parse_affinity_mask("0,2,4-5").unwrap(), 53);
    assert_eq!(parse_affinity_mask("63").unwrap(), 0x8000_0000_0000_0000);
    assert_eq!(format_affinity_mask(53), "0,2,4,5");
    assert_eq!(format_affinity_mask(15), "0-3");
    for bad in ["-1", "64", "3-1", "x"] {
        assert!(parse_affinity_mask(bad).is_err(), "expected err for {bad}");
    }

    for bad in ["", "   ", "a/b", "a\\b", "a\0b"] {
        assert!(validate_service_name(bad).is_err(), "expected err for {bad:?}");
    }

    assert!(is_valid_hook("Start", "Pre"));
    assert!(is_valid_hook("Start", "Post"));
    assert!(is_valid_hook("Stop", "Pre"));
    assert!(!is_valid_hook("Stop", "Post"));
    assert!(is_valid_hook("Exit", "Post"));
    assert!(!is_valid_hook("Exit", "Pre"));
    assert!(is_valid_hook("Power", "Change"));
    assert!(is_valid_hook("Power", "Resume"));
    assert!(is_valid_hook("Rotate", "Pre"));
    assert!(is_valid_hook("Rotate", "Post"));

    assert_eq!(
        parse_exit_rules_text("0=Exit\n1=Restart\nDefault=Ignore")
            .unwrap()
            .len(),
        3
    );
    assert!(parse_exit_rules_text("abc=Exit").is_err());
    assert_eq!(
        parse_hooks_text("Start/Pre=C:\\prep.cmd\nExit/Post=C:\\done.cmd")
            .unwrap()
            .len(),
        2
    );
    assert!(parse_hooks_text("Stop/Post=C:\\bad.cmd").is_err());

    assert_eq!(quote_windows_argument("plain"), "plain");
    assert_eq!(
        quote_windows_argument(r"C:\Program Files\app.exe"),
        r#""C:\Program Files\app.exe""#
    );
    assert_eq!(
        quote_windows_argument(r#"a"b\"#),
        r#""a\"b\\""#
    );

    let bad_interactive = NssmServiceConfiguration {
        name: "svc".to_string(),
        application: "C:\\app.exe".to_string(),
        service_account: r"DOMAIN\user".to_string(),
        interactive: true,
        ..Default::default()
    };
    assert!(validate_configuration(&bad_interactive).is_err());

    let bad_env = NssmServiceConfiguration {
        name: "svc".to_string(),
        application: "C:\\app.exe".to_string(),
        environment_extra: vec!["NO_EQUALS".to_string()],
        ..Default::default()
    };
    assert!(validate_configuration(&bad_env).is_err());
}

#[test]
fn double_null_round_trip_append_and_remove() {
    let block = double_null::from_strings(&["FOO=1", "BAR=2"]);
    assert_eq!(block, "FOO=1\0BAR=2\0\0");
    assert_eq!(double_null::format_double_null(&block), "FOO=1\r\nBAR=2");
    assert_eq!(
        double_null::unformat_double_null("FOO=1\r\n\r\nBAR=2\r\n"),
        Some("FOO=1\0BAR=2\0\0".to_string())
    );
    let updated = double_null::append_to_double_null(&block, "foo=9", 4, false);
    assert_eq!(double_null::to_strings(&updated), vec!["foo=9", "BAR=2"]);
    let removed = double_null::remove_from_double_null(&updated, "BAR=", 4, true);
    assert_eq!(double_null::to_strings(&removed), vec!["foo=9"]);
}

#[test]
fn preview_and_risk_confirmation_match_legacy_rules() {
    assert_eq!(
        RISK_CONFIRMATION_FIELDS,
        [
            "application",
            "appParameters",
            "appDirectory",
            "serviceAccount",
            "interactive",
            "startupType",
        ]
    );
    let before = NssmServiceConfiguration {
        name: "svc".to_string(),
        application: "C:\\app.exe".to_string(),
        ..Default::default()
    };
    let cosmetic = NssmServiceConfiguration {
        description: "Updated".to_string(),
        ..before.clone()
    };
    assert!(!requires_risk_confirmation(Some(&before), &cosmetic, false));
    assert!(requires_risk_confirmation(Some(&before), &cosmetic, true));

    let risky = NssmServiceConfiguration {
        startup_type: NssmStartupType::Disabled,
        ..before.clone()
    };
    assert!(requires_risk_confirmation(Some(&before), &risky, false));

    let diffs = configuration_diff(&before, &risky);
    assert_eq!(diffs.len(), 1);
    assert_eq!(diffs[0].field, "startupType");
    assert!(diffs[0].high_risk);

    let key1 = approval_key("save", "svc", Some(&risky));
    let key2 = approval_key("save", "svc", Some(&risky));
    let key3 = approval_key("save", "svc", Some(&cosmetic));
    assert_eq!(key1, key2);
    assert_ne!(key1, key3);

    let preview = validate_and_preview("save", Some(&before), &risky, false);
    assert!(preview.valid);
    assert!(preview.requires_risk_confirmation);
    assert!(preview.impact_text.contains("startupType"));
}

#[test]
fn manifest_commands_and_broker_operation_allowlists_match_security_tests() {
    assert_eq!(COMMANDS.len(), 10);
    assert_eq!(PRIVILEGED_OPERATIONS.len(), 9);
    for q in [
        "nssm-manager.health",
        "nssm-manager.list",
        "nssm-manager.get",
        "nssm-manager.validate",
    ] {
        assert!(!requires_elevation(q));
    }
    for m in [
        "nssm-manager.install",
        "nssm-manager.apply",
        "nssm-manager.remove",
        "nssm-manager.control",
        "nssm-manager.migrate",
        "nssm-manager.rollback",
    ] {
        assert!(requires_elevation(m));
    }

    let all_names: BTreeSet<&str> = PRIVILEGED_OPERATIONS
        .iter()
        .flat_map(|op| allowed_arguments(op).unwrap().iter().copied())
        .collect();

    for op in PRIVILEGED_OPERATIONS {
        let allowed = allowed_arguments(op).unwrap();
        let mut accepted = Map::new();
        for name in allowed {
            accepted.insert((*name).to_string(), json!("value"));
        }
        validate_arguments(op, &accepted).unwrap();

        for foreign in all_names.iter().filter(|n| !allowed.contains(*n)) {
            let mut leaked = accepted.clone();
            leaked.insert((*foreign).to_string(), json!("value"));
            let err = validate_arguments(op, &leaked).unwrap_err().to_string();
            assert_eq!(err, format!("Argument '{foreign}' is not allowed for {op}."));
        }

        let mut recased = Map::new();
        recased.insert(allowed[0].to_ascii_uppercase(), json!("value"));
        assert!(validate_arguments(op, &recased).is_err());
    }

    assert!(validate_arguments("nssm-manager.uninstall", &Map::new()).is_err());
}

#[test]
fn broker_envelope_validation_and_result_binding() {
    let temp = TempDir::new("broker-env");
    let broker_path = temp.path().join("MyPowerTools.ElevatedBroker.exe");
    fs::write(&broker_path, b"broker").unwrap();
    let hash = sha256_file_hex_lower(&broker_path).unwrap();
    let token = "0123456789abcdef0123456789abcdef";
    let now = now_unix_ms();

    let mut args = Map::new();
    args.insert("serviceName".to_string(), json!("mpt-test"));
    args.insert("action".to_string(), json!("stop"));
    args.insert("expectedImagePath".to_string(), json!(r"C:\host\nssm-manager.exe"));

    let (_env, bytes, digest) =
        build_request_envelope("nssm-manager.control", token, &args, &broker_path, &hash, now)
            .unwrap();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    validate_envelope(&parsed, token, &broker_path, &hash, now).unwrap();

    // Extra field rejected.
    let mut extra = parsed.clone();
    extra["reason"] = json!("please");
    assert_eq!(
        validate_envelope(&extra, token, &broker_path, &hash, now)
            .unwrap_err()
            .to_string(),
        "Request fields are invalid."
    );

    // Wrong schema / module / token rejected.
    let mut bad_schema = parsed.clone();
    bad_schema["schemaVersion"] = json!(2);
    assert_eq!(
        validate_envelope(&bad_schema, token, &broker_path, &hash, now)
            .unwrap_err()
            .to_string(),
        "Request identity is invalid."
    );

    // Expired request rejected.
    let mut expired = parsed.clone();
    expired["createdAt"] = json!(format_unix_ms_utc(now - 8 * 60 * 1000));
    expired["expiresAt"] = json!(format_unix_ms_utc(now - 3 * 60 * 1000));
    assert_eq!(
        validate_envelope(&expired, token, &broker_path, &hash, now)
            .unwrap_err()
            .to_string(),
        "Request lifetime is invalid."
    );

    // Result binding checks.
    let result_path = temp.path().join(format!("{token}.result.json"));
    write_result_file(
        &result_path,
        token,
        &digest,
        true,
        "completed",
        json!({ "removed": "mpt-test" }),
    )
    .unwrap();
    let payload =
        read_and_validate_result(&result_path, token, &digest, "nssm-manager.remove").unwrap();
    assert_eq!(payload["removed"], "mpt-test");

    assert!(
        read_and_validate_result(
            &result_path,
            "fedcba9876543210fedcba9876543210",
            &digest,
            "nssm-manager.remove"
        )
        .is_err()
    );
    assert!(
        read_and_validate_result(&result_path, token, &"2".repeat(64), "nssm-manager.remove")
            .is_err()
    );

    // Oversized result rejected.
    let big = temp.path().join("big.result.json");
    fs::write(&big, vec![b'x'; MAX_RESULT_BYTES + 1]).unwrap();
    assert_eq!(
        read_and_validate_result(&big, token, &digest, "nssm-manager.remove")
            .unwrap_err()
            .to_string(),
        "Elevated Broker result size is invalid."
    );

    // Remote failure surfaces typed BrokerOperationError.
    let fail_path = temp.path().join("fail.result.json");
    write_result_file(
        &fail_path,
        token,
        &digest,
        false,
        "Service ImagePath changed after approval.",
        json!({
            "exceptionType": "System.InvalidOperationException",
            "nativeErrorCode": 1060
        }),
    )
    .unwrap();
    let err = read_and_validate_result(&fail_path, token, &digest, "nssm-manager.apply")
        .unwrap_err();
    let op_err = err.downcast_ref::<BrokerOperationError>().unwrap();
    assert_eq!(op_err.operation, "nssm-manager.apply");
    assert_eq!(op_err.native_error_code, Some(1060));

    // CLI option gate.
    assert!(validate_broker_command_line(&[]).is_err());
    assert!(
        validate_broker_command_line(&[
            "--request-file".to_string(),
            "req.json".to_string(),
            "--token".to_string(),
            token.to_string(),
            "--digest".to_string(),
            digest.clone(),
            "--broker-sha256".to_string(),
            hash.clone(),
        ])
        .is_ok()
    );
}

#[test]
fn migration_snapshot_round_trip_and_traversal_rejection() {
    let temp = TempDir::new("migrations");
    assert!(migration_snapshot_path(temp.path(), "../escape").is_err());
    assert!(migration_snapshot_path(temp.path(), "a\\b").is_err());
    assert!(migration_snapshot_path(temp.path(), "..").is_err());

    let snapshot = NssmMigrationSnapshot {
        schema_version: 1,
        service_name: "DemoSvc".to_string(),
        original_image_path: r"C:\nssm\nssm.exe".to_string(),
        configuration: NssmServiceConfiguration {
            name: "DemoSvc".to_string(),
            application: r"C:\app\demo.exe".to_string(),
            hooks: vec![NssmHook {
                event: "Start".to_string(),
                action: "Pre".to_string(),
                command: r"C:\scripts\pre.cmd".to_string(),
            }],
            ..Default::default()
        },
        created_at: format_unix_ms_utc(now_unix_ms()),
        state: NssmServiceState::Running,
        registry_keys: Some(vec![NssmRegistryKeySnapshot {
            relative_path: "Parameters".to_string(),
            values: vec![NssmRegistryValueSnapshot {
                name: "Raw".to_string(),
                kind: 3,
                string_value: None,
                multi_string_value: None,
                dword_value: None,
                binary_value: Some(vec![1, 2, 3, 4]),
            }],
        }]),
    };

    write_migration_snapshot_atomic(temp.path(), &snapshot).unwrap();
    let loaded = read_migration_snapshot(temp.path(), "DemoSvc").unwrap();
    assert_eq!(loaded, snapshot);
    assert_eq!(list_migration_snapshots(temp.path()).unwrap(), vec!["DemoSvc"]);
}

#[tokio::test]
async fn execute_dispatches_all_commands_through_fake_backends_and_enforces_security() {
    let temp = TempDir::new("exec");
    let svc = NssmServiceSnapshot {
        name: "DemoSvc".to_string(),
        display_name: "Demo Service".to_string(),
        description: "Test".to_string(),
        application: r"C:\demo\demo.exe".to_string(),
        image_path: r"C:\host\nssm-manager.exe".to_string(),
        state: NssmServiceState::Running,
        startup_type: NssmStartupType::Automatic,
        process_id: 1234,
        is_nssm_compatible: true,
        is_managed_by_c_sharp: true,
    };
    let cfg = NssmServiceConfiguration {
        name: "DemoSvc".to_string(),
        display_name: "Demo Service".to_string(),
        application: r"C:\demo\demo.exe".to_string(),
        ..Default::default()
    };
    let reader = FakeReadBackend {
        services: vec![svc],
        configs: vec![cfg.clone()],
        elevated: false,
        supported: true,
    };
    let transport = Arc::new(FakeBrokerTransport::new(&temp));
    let recorded = Arc::clone(&transport.recorded_requests);

    // Health
    let health = execute_with_backends(
        temp.path(),
        "nssm-manager.health",
        json!({}),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(health["version"], "2.24.101");
    assert_eq!(health["elevated"], false);

    // List
    let list = execute_with_backends(
        temp.path(),
        "nssm-manager.list",
        json!({}),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(*root_state(temp.path()).last_service_count.lock().unwrap(), 1);

    // Get
    let got = execute_with_backends(
        temp.path(),
        "nssm-manager.get",
        json!({ "serviceName": "DemoSvc" }),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(got["name"], "DemoSvc");

    // Validate (with baseline preview)
    let val = execute_with_backends(
        temp.path(),
        "nssm-manager.validate",
        json!({
            "configuration": {
                "name": "DemoSvc",
                "application": "C:\\demo\\new.exe"
            },
            "baseline": cfg
        }),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(val["valid"], true);
    assert_eq!(val["preview"]["requiresRiskConfirmation"], true);

    // Nested plain password inside configuration and password on non-install/apply commands remain rejected.
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.apply",
            json!({
                "configuration": {
                    "name": "DemoSvc",
                    "application": "C:\\demo\\demo.exe",
                    "servicePassword": "secret"
                }
            }),
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.control",
            json!({
                "serviceName": "DemoSvc",
                "action": "stop",
                "password": "secret"
            }),
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );

    // Stale expectedImagePath rejected before broker invocation
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.control",
            json!({
                "serviceName": "DemoSvc",
                "action": "stop",
                "expectedImagePath": "C:\\tampered.exe"
            }),
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert!(recorded.lock().unwrap().is_empty());

    // Custom service-account password on apply routes exclusively via SecretBytes + passwordPipe (never in JSON).
    let custom_pw_out = execute_with_backends(
        temp.path(),
        "nssm-manager.apply",
        json!({
            "configuration": {
                "name": "DemoSvc",
                "application": "C:\\demo\\demo.exe",
                "serviceAccount": "DOMAIN\\svc-user"
            },
            "password": "top-secret-password"
        }),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(custom_pw_out["ok"], true);
    {
        let reqs = recorded.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let (op, env_json, pipe) = &reqs[0];
        assert_eq!(op, "nssm-manager.apply");
        assert!(pipe.as_deref().is_some_and(|p| p.starts_with("mpt-nssm-secret-")));
        assert!(!env_json.to_string().contains("top-secret-password"));
    }
    assert!(transport.recorded_passwords.lock().unwrap()[0].is_some());
    recorded.lock().unwrap().clear();

    // Valid control, install, apply, remove, migrate, rollback all route via broker.
    for (cmd, args) in [
        ("nssm-manager.install", json!({ "configuration": { "name": "NewSvc", "application": "C:\\a.exe" } })),
        ("nssm-manager.apply", json!({ "configuration": cfg })),
        ("nssm-manager.control", json!({ "serviceName": "DemoSvc", "action": "rotate" })),
        ("nssm-manager.migrate", json!({ "serviceName": "DemoSvc" })),
        ("nssm-manager.rollback", json!({ "serviceName": "DemoSvc" })),
        ("nssm-manager.remove", json!({ "serviceName": "DemoSvc" })),
    ] {
        let out = execute_with_backends(
            temp.path(),
            cmd,
            args,
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(out["ok"], true);
    }
    assert_eq!(recorded.lock().unwrap().len(), 6);
    // All staged request/result files must be cleaned up.
    assert_eq!(fs::read_dir(&transport.request_root).unwrap().count(), 0);

    // Unknown command rejected
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.unknown",
            json!({}),
            &reader,
            None,
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn cancellation_releases_caller_without_waiting_for_consent() {
    let temp = TempDir::new("cancel");
    let broker_path = temp.path().join("MyPowerTools.ElevatedBroker.exe");
    fs::write(&broker_path, b"fake").unwrap();
    let broker_hash = sha256_file_hex_lower(&broker_path).unwrap();
    let request_root = temp.path().join("requests");
    fs::create_dir_all(&request_root).unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn BrokerTransport> = Arc::new(BlockingBrokerTransport {
        broker_path,
        broker_hash,
        request_root: request_root.clone(),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let mut args = Map::new();
    args.insert("serviceName".to_string(), json!("DemoSvc"));
    args.insert("action".to_string(), json!("stop"));
    args.insert("expectedImagePath".to_string(), json!(r"C:\host\nssm-manager.exe"));

    let task = tokio::spawn(async move {
        execute_elevated_with_transport(
            transport,
            "nssm-manager.control",
            &args,
            None,
            cancel_trigger,
        )
        .await
    });

    entered.notified().await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("caller must not block after cancel")
        .expect("join ok");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("permission.cancelled"));
    release.notified().await;
    assert_eq!(fs::read_dir(&request_root).unwrap().count(), 0);
}

#[tokio::test]
async fn background_run_idles_and_exits_cleanly_on_cancel() {
    let temp = TempDir::new("bg-run");
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let root = temp.path().to_path_buf();
    let handle = tokio::spawn(async move { run(root, "nssm-manager.watch".to_string(), cancel_bg).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(root_state(temp.path()).is_unit_active("nssm-manager.watch"));
    cancel.cancel();
    handle.await.unwrap().unwrap();
    assert!(!root_state(temp.path()).is_unit_active("nssm-manager.watch"));
}

struct LateWritingBrokerTransport {
    broker_path: PathBuf,
    broker_hash: String,
    request_root: PathBuf,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl BrokerTransport for LateWritingBrokerTransport {
    fn prepare(&self) -> Result<(PathBuf, String, PathBuf)> {
        Ok((
            self.broker_path.clone(),
            self.broker_hash.clone(),
            self.request_root.clone(),
        ))
    }

    fn launch_and_wait(
        &self,
        request: &BrokerLaunchRequest,
        _password: Option<&SecretBytes>,
        cancel: CancellationToken,
    ) -> Result<i32> {
        self.entered.notify_one();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Simulate a broker process that finishes writing its result right after cancel.
        let _ = write_result_file(
            &request.result_path,
            &request.token,
            &request.digest,
            true,
            "completed-late",
            json!({ "ok": true }),
        );
        self.release.notify_one();
        Ok(0)
    }
}

#[tokio::test]
async fn pre_cancelled_and_late_result_cancellation_leave_no_artifacts() {
    let temp = TempDir::new("cancel-late");
    let broker_path = temp.path().join("mpt-broker.exe");
    fs::write(&broker_path, b"fake-rust-broker").unwrap();
    let broker_hash = sha256_file_hex_lower(&broker_path).unwrap();
    let request_root = temp.path().join("requests");
    fs::create_dir_all(&request_root).unwrap();

    // 1. Pre-cancelled token short-circuits backend before touching reader or broker.
    let reader = FakeReadBackend {
        services: vec![],
        configs: vec![],
        elevated: false,
        supported: true,
    };
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let err = execute_with_backends(
        temp.path(),
        "nssm-manager.list",
        json!({}),
        &reader,
        None,
        pre_cancel,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("permission.cancelled"));

    // 2. Late-writing worker cleans up its late result file after caller cancel.
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let transport: Arc<dyn BrokerTransport> = Arc::new(LateWritingBrokerTransport {
        broker_path,
        broker_hash,
        request_root: request_root.clone(),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let mut args = Map::new();
    args.insert("serviceName".to_string(), json!("DemoSvc"));
    args.insert("action".to_string(), json!("stop"));
    args.insert("expectedImagePath".to_string(), json!(r"C:\orig\svc.exe"));
    let task = tokio::spawn(async move {
        execute_elevated_with_transport(
            transport,
            "nssm-manager.control",
            &args,
            None,
            cancel_bg,
        )
        .await
    });
    entered.notified().await;
    cancel.cancel();
    let res = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("caller released promptly")
        .expect("join ok");
    assert!(res.unwrap_err().to_string().contains("permission.cancelled"));
    release.notified().await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    assert_eq!(fs::read_dir(&request_root).unwrap().count(), 0);
}

#[test]
fn mpt_broker_wire_compatibility_and_envelope_security_gates() {
    let temp = TempDir::new("mpt-broker-wire");
    let rust_broker = temp.path().join("mpt-broker.exe");
    let legacy_broker = temp.path().join("MyPowerTools.ElevatedBroker.exe");
    fs::write(&rust_broker, b"MZ-rust").unwrap();
    fs::write(&legacy_broker, b"MZ-legacy").unwrap();
    assert!(is_rust_broker_path(&rust_broker));
    assert!(!is_rust_broker_path(&legacy_broker));

    let cfg = NssmServiceConfiguration {
        name: "WireSvc".to_string(),
        application: r"C:\app\svc.exe".to_string(),
        startup_type: NssmStartupType::DelayedAutomatic,
        default_exit_action: NssmExitAction::Suicide,
        exit_rules: vec![mpt_nssm_manager::models::NssmExitRule {
            exit_code: Some(1),
            action: NssmExitAction::Ignore,
        }],
        ..Default::default()
    };

    let rust_cfg = prepare_configuration_for_broker(&cfg, &rust_broker).unwrap();
    assert_eq!(rust_cfg["startupType"], "DelayedAutomatic");
    assert_eq!(rust_cfg["defaultExitAction"], "Suicide");
    assert_eq!(rust_cfg["exitRules"][0]["action"], "Ignore");

    let legacy_cfg = prepare_configuration_for_broker(&cfg, &legacy_broker).unwrap();
    assert_eq!(legacy_cfg["startupType"], 1);
    assert_eq!(legacy_cfg["defaultExitAction"], 3);
    assert_eq!(legacy_cfg["exitRules"][0]["action"], 1);

    // NssmServiceSnapshot accepts mpt-broker's `isManagedByCsharp` alias and string enums.
    let snap: NssmServiceSnapshot = serde_json::from_value(json!({
        "name": "WireSvc",
        "displayName": "Wire",
        "description": "",
        "application": "C:\\app.exe",
        "imagePath": "C:\\host\\nssm-manager.exe",
        "state": "Running",
        "startupType": "DelayedAutomatic",
        "processId": 77,
        "isNssmCompatible": true,
        "isManagedByCsharp": true
    }))
    .unwrap();
    assert!(snap.is_managed_by_c_sharp);
    assert_eq!(snap.state, NssmServiceState::Running);
    assert_eq!(snap.startup_type, NssmStartupType::DelayedAutomatic);

    // NssmRegistryValueSnapshot accepts both base64 strings and byte arrays.
    let from_b64: NssmRegistryValueSnapshot = serde_json::from_value(json!({
        "name": "Raw",
        "kind": 3,
        "stringValue": null,
        "multiStringValue": null,
        "dwordValue": null,
        "binaryValue": "AQIDBA=="
    }))
    .unwrap();
    let from_arr: NssmRegistryValueSnapshot = serde_json::from_value(json!({
        "name": "Raw",
        "kind": 3,
        "stringValue": null,
        "multiStringValue": null,
        "dwordValue": null,
        "binaryValue": [1, 2, 3, 4]
    }))
    .unwrap();
    assert_eq!(from_b64.binary_value, Some(vec![1, 2, 3, 4]));
    assert_eq!(from_arr.binary_value, Some(vec![1, 2, 3, 4]));

    // Envelope rejects foreign argument keys, case-shifted keys, relative broker path, and plain password.
    let hash = sha256_file_hex_lower(&rust_broker).unwrap();
    let token = "0123456789abcdef0123456789abcdef";
    let now = now_unix_ms();
    let base_args = json!({
        "serviceName": "WireSvc",
        "action": "stop",
        "expectedImagePath": "C:\\orig\\svc.exe"
    })
    .as_object()
    .unwrap()
    .clone();
    let (_env, bytes, digest) =
        build_request_envelope("nssm-manager.control", token, &base_args, &rust_broker, &hash, now)
            .unwrap();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap();
    assert!(validate_envelope(&parsed, token, &rust_broker, &hash, now).is_ok());

    let mut foreign_arg = parsed.clone();
    foreign_arg["arguments"]["executablePath"] = json!(r"C:\evil\nssm-manager.exe");
    assert!(validate_envelope(&foreign_arg, token, &rust_broker, &hash, now).is_err());

    let mut rel_broker = parsed.clone();
    rel_broker["broker"]["path"] = json!("mpt-broker.exe");
    assert!(validate_envelope(&rel_broker, token, &rust_broker, &hash, now).is_err());

    let mut leaked_pw = parsed.clone();
    leaked_pw["arguments"]["Password"] = json!("hunter2");
    assert!(validate_envelope(&leaked_pw, token, &rust_broker, &hash, now).is_err());

    // CLI duplicate option rejection.
    let dup_cli = vec![
        "--request-file".to_string(),
        "a.json".to_string(),
        "--request-file".to_string(),
        "b.json".to_string(),
        "--token".to_string(),
        token.to_string(),
        "--digest".to_string(),
        digest.clone(),
        "--broker-sha256".to_string(),
        hash.clone(),
    ];
    assert!(validate_broker_command_line(&dup_cli).is_err());

    // Request path validation rejects traversal and wrong filename.
    let req_root = temp.path().join("requests");
    fs::create_dir_all(&req_root).unwrap();
    assert!(validate_request_path(&req_root.join(format!("{token}.json")), token, &req_root).is_ok());
    assert!(validate_request_path(&req_root.join("other.json"), token, &req_root).is_err());
    assert!(validate_request_path(&req_root.join("..").join(format!("{token}.json")), token, &req_root).is_err());
    assert!(!is_path_inside(&req_root, &req_root.join("..").join("escape.json")));
    assert_eq!(normalize_lexical(Path::new("/a/b/../c")), PathBuf::from("/a/c"));

    // Deeply nested result JSON (> 32) rejected.
    let mut deep = json!({ "leaf": 1 });
    for _ in 0..40 {
        deep = json!({ "nested": deep });
    }
    let deep_path = temp.path().join("deep.result.json");
    write_result_file(&deep_path, token, &digest, true, "completed", deep).unwrap();
    assert!(read_and_validate_result(&deep_path, token, &digest, "nssm-manager.control").is_err());

    // Directory passed as result path rejected.
    let dir_res = temp.path().join("dir.result.json");
    fs::create_dir_all(&dir_res).unwrap();
    assert!(read_and_validate_result(&dir_res, token, &digest, "nssm-manager.control").is_err());
}

#[test]
fn typed_validation_covers_registry_imagepath_paths_and_passwords() {
    let mut reg_set = Map::new();
    reg_set.insert("serviceName".to_string(), json!("DemoSvc"));
    reg_set.insert("parameter".to_string(), json!("AppStdout"));
    reg_set.insert("values".to_string(), json!([r"C:\logs\out.log"]));
    reg_set.insert("expectedImagePath".to_string(), json!(r"C:\host\nssm-manager.exe"));
    assert!(validate_operation_payload("nssm-manager.registry-set", &reg_set).is_ok());

    let mut bad_param = reg_set.clone();
    bad_param.insert("parameter".to_string(), json!("AppDoesNotExist"));
    assert!(validate_operation_payload("nssm-manager.registry-set", &bad_param).is_err());

    let mut reg_reset = Map::new();
    reg_reset.insert("serviceName".to_string(), json!("DemoSvc"));
    reg_reset.insert("parameter".to_string(), json!("AppRotateOnline"));
    reg_reset.insert("expectedImagePath".to_string(), json!(r"C:\host\nssm-manager.exe"));
    assert!(validate_operation_payload("nssm-manager.registry-reset", &reg_reset).is_ok());

    let mut img_args = Map::new();
    img_args.insert("serviceName".to_string(), json!("DemoSvc"));
    img_args.insert("imagePath".to_string(), json!(r"C:\ProgramData\MyPowerTools\bin\nssm-manager\2.24.101\nssm-manager.exe"));
    img_args.insert("expectedImagePath".to_string(), json!(r"C:\nssm\nssm.exe"));
    assert!(validate_operation_payload("nssm-manager.imagepath", &img_args).is_ok());

    assert!(validate_managed_executable_path(r"C:\ProgramData\MyPowerTools\bin\nssm-manager\2.24.101\nssm-manager.exe").is_ok());
    assert!(validate_managed_executable_path(r"C:\bin\evil.exe").is_err());
    assert!(validate_managed_executable_path("nssm-manager.exe").is_err());
    assert!(validate_managed_executable_path(r"C:\a\..\b\nssm-manager.exe").is_err());
    assert!(validate_absolute_executable_path("exe", "relative/path.exe").is_err());
    assert!(validate_secret_pipe_name("mpt-nssm-secret-abcdef").is_ok());
    assert!(validate_secret_pipe_name("wrong-prefix").is_err());
    assert!(validate_secret_pipe_name("mpt-nssm-secret-a\\b").is_err());
    assert!(validate_start_arguments(&["--flag".to_string()]).is_ok());
    assert!(validate_start_arguments(&["bad\0arg".to_string()]).is_err());
    assert!(validate_service_name("svc:ads").is_err());
    assert!(validate_service_name("svc\nline").is_err());

    let pw_obj = json!({ "configuration": { "SERVICE_PASSWORD": "x" } })
        .as_object()
        .unwrap()
        .clone();
    assert!(reject_plain_password_fields(&pw_obj).is_err());

    // Non-ASCII UTF-8 prefix length handling in double_null.
    let dn = double_null::from_strings(&["名称=1", "其他=2"]);
    let updated = double_null::append_to_double_null(&dn, "名称=9", 3, true);
    assert_eq!(double_null::to_strings(&updated), vec!["名称=9", "其他=2"]);
    let removed = double_null::remove_from_double_null(&updated, "其他=", 3, true);
    assert_eq!(double_null::to_strings(&removed), vec!["名称=9"]);
}

#[tokio::test]
async fn migration_rollback_cycle_and_path_and_pipe_guards() {
    let temp = TempDir::new("mig-cycle");
    let orig_image = r"C:\nssm\nssm.exe";
    let managed_image = r"C:\ProgramData\MyPowerTools\bin\nssm-manager\2.24.101\nssm-manager.exe";
    let svc = NssmServiceSnapshot {
        name: "MigSvc".to_string(),
        display_name: "Mig Service".to_string(),
        description: "Before migration".to_string(),
        application: r"C:\demo\worker.exe".to_string(),
        image_path: orig_image.to_string(),
        state: NssmServiceState::Running,
        startup_type: NssmStartupType::Automatic,
        process_id: 512,
        is_nssm_compatible: true,
        is_managed_by_c_sharp: false,
    };
    let cfg = NssmServiceConfiguration {
        name: "MigSvc".to_string(),
        display_name: "Mig Service".to_string(),
        application: r"C:\demo\worker.exe".to_string(),
        ..Default::default()
    };
    let reader = FakeReadBackend {
        services: vec![svc.clone()],
        configs: vec![cfg.clone()],
        elevated: false,
        supported: true,
    };
    let transport = Arc::new(FakeBrokerTransport::new(&temp));

    // Reject relative and wrong-filename executablePath before broker launch.
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.migrate",
            json!({ "serviceName": "MigSvc", "executablePath": "nssm-manager.exe" }),
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert!(
        execute_with_backends(
            temp.path(),
            "nssm-manager.migrate",
            json!({ "serviceName": "MigSvc", "executablePath": r"C:\bin\other.exe" }),
            &reader,
            Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );
    assert!(transport.recorded_requests.lock().unwrap().is_empty());

    // Persist migration snapshot and verify migrate -> rollback sequence.
    let snap = NssmMigrationSnapshot {
        schema_version: 1,
        service_name: "MigSvc".to_string(),
        original_image_path: orig_image.to_string(),
        configuration: cfg.clone(),
        created_at: format_unix_ms_utc(now_unix_ms()),
        state: NssmServiceState::Running,
        registry_keys: None,
    };
    write_migration_snapshot_atomic(temp.path(), &snap).unwrap();
    let health = execute_with_backends(
        temp.path(),
        "nssm-manager.health",
        json!({}),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(health["migrationSnapshots"], json!(["MigSvc"]));

    // Reject unknown snapshot schema version.
    let bad_snap_path = migration_snapshot_path(temp.path(), "BadSchema").unwrap();
    fs::write(
        &bad_snap_path,
        serde_json::to_vec(&json!({
            "schemaVersion": 99,
            "serviceName": "BadSchema",
            "originalImagePath": orig_image,
            "configuration": cfg,
            "createdAt": format_unix_ms_utc(now_unix_ms()),
            "state": 1
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(read_migration_snapshot(temp.path(), "BadSchema").is_err());

    execute_with_backends(
        temp.path(),
        "nssm-manager.migrate",
        json!({
            "serviceName": "MigSvc",
            "executablePath": managed_image,
            "expectedImagePath": orig_image
        }),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();

    execute_with_backends(
        temp.path(),
        "nssm-manager.rollback",
        json!({ "serviceName": "MigSvc", "expectedImagePath": orig_image }),
        &reader,
        Some(Arc::clone(&transport) as Arc<dyn BrokerTransport>),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(transport.recorded_requests.lock().unwrap().len(), 2);

    // Reject caller-supplied passwordPipe spoofing.
    let mut spoof = Map::new();
    spoof.insert("serviceName".to_string(), json!("MigSvc"));
    spoof.insert("expectedImagePath".to_string(), json!(orig_image));
    spoof.insert("passwordPipe".to_string(), json!("mpt-nssm-secret-spoof"));
    assert!(
        execute_elevated_with_transport(
            Arc::clone(&transport) as Arc<dyn BrokerTransport>,
            "nssm-manager.remove",
            &spoof,
            None,
            CancellationToken::new(),
        )
        .await
        .is_err()
    );

    // Reject password on operations whose allowlist excludes passwordPipe.
    let mut ctrl = Map::new();
    ctrl.insert("serviceName".to_string(), json!("MigSvc"));
    ctrl.insert("action".to_string(), json!("stop"));
    ctrl.insert("expectedImagePath".to_string(), json!(orig_image));
    let secret = SecretBytes::from_utf8_secret("s3cr3t".to_string());
    assert!(
        execute_elevated_with_transport(
            Arc::clone(&transport) as Arc<dyn BrokerTransport>,
            "nssm-manager.control",
            &ctrl,
            Some(&secret),
            CancellationToken::new(),
        )
        .await
        .is_err()
    );

    // Reject tampered broker binary whose contents changed after prepare().
    fs::write(&transport.broker_path, b"TAMPERED-BROKER").unwrap();
    assert!(
        execute_elevated_with_transport(
            Arc::clone(&transport) as Arc<dyn BrokerTransport>,
            "nssm-manager.control",
            &ctrl,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("Broker hash mismatch")
    );
}
