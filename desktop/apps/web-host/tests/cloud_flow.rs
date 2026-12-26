//! Integration tests verifying `mpt-web` cloud login output contract parity against
//! `desktop/apps/desktop/src/external.rs` and `desktop/tools/transfer-cloud` (B06).
//!
//! Uses only public `mpt-web` APIs and isolated in-memory / temporary fixtures.
//! No live browsers, no network I/O, and no user credential store access.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mpt_web::{
    BAIDU_CALLBACK_HOST, BAIDU_DRIVER_TXT, BAIDU_HTTP_TIMEOUT, BAIDU_OPENLIST_REQUEST_URL,
    BackendLaunchConfig, CliCommand, CloudAuthorizationResult, CloudLoginHost,
    CloudNavigationAction, CloudProvider, EphemeralProfileGuard, ExternalFallbackPolicy,
    ExternalUrlLauncher, HostBounds, HostError, HostEvent, HostEventPayload,
    MAX_OPENLIST_RESPONSE_BYTES, ManualClock, OriginPolicy, PrivacyBoundary, QUARK_LOGIN_URL,
    SurfaceKind, SurfaceState, WebBackend, WebBackendFactory, WebHostManager, WebPrivileges,
    baidu_refresh_token, classify_cloud_navigation, extract_quark_cookie,
    parse_baidu_login_url_from_openlist, parse_cli_args, parse_cloud_login_stdout, redact_secrets,
    sanitize_url_for_log, validate_and_decorate_baidu_login_url,
};
use serde_json::{Value, json};
use url::Url;

const EXTERNAL_MAX_STDOUT_BYTES: usize = 128 * 1024;
const TRANSFER_CLOUD_MAX_CREDENTIAL_BYTES: usize = 32_768;

const FIXTURE_OPERATION_ID: &str = "0123456789abcdef0123456789abcdef";
const FIXTURE_QUARK_PUUS: &str = "FIXTURE_QUARK_PUUS_SECRET_98765";
const FIXTURE_QUARK_COOKIE: &str = "session=fixture_sid_123; __puus=FIXTURE_QUARK_PUUS_SECRET_98765";
const FIXTURE_BAIDU_REFRESH: &str = "FIXTURE_BAIDU_REFRESH_SECRET_54321";
const FIXTURE_BDUSS: &str = "FIXTURE_BDUSS_SECRET_11223";
const FIXTURE_STOKEN: &str = "FIXTURE_STOKEN_SECRET_44556";
const FIXTURE_BEARER: &str = "FIXTURE_BEARER_SECRET_77889";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn baidu_fragment(driver: &str, refresh_token: &str) -> String {
    let payload = json!({
        "driver_txt": driver,
        "refresh_token": refresh_token,
    })
    .to_string();
    encode_base64(payload.as_bytes())
}

fn baidu_callback_url(origin: &str, driver: &str, refresh_token: &str) -> String {
    format!("{origin}#{}", baidu_fragment(driver, refresh_token))
}

fn object_keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("expected JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

/// Models `desktop/tools/transfer-cloud` `authorize.begin` output when
/// `nativeAuthorizationAvailable == true`.
fn fixture_authorize_begin_response(provider: CloudProvider) -> Value {
    let auth_url = match provider {
        CloudProvider::Quark => QUARK_LOGIN_URL,
        CloudProvider::Baidu => "https://api.oplist.org/",
    };
    json!({
        "operationId": FIXTURE_OPERATION_ID,
        "providerId": provider.id(),
        "accountId": Value::Null,
        "state": "waiting",
        "authorizationUrl": auth_url,
        "error": Value::Null,
        "recovery": "现有文件互传仍可使用自动方式；无需提供 Cookie、开发者令牌或管理员密码。",
    })
}

/// Mirrors `desktop/apps/desktop/src/external.rs::login` parsing and output mapping.
fn mirror_external_login(
    args: &Value,
    started: &Value,
    exit_ok: bool,
    stdout: &[u8],
) -> Result<Option<Value>, &'static str> {
    let provider = args["providerId"].as_str().ok_or("missing-provider")?;
    if !matches!(provider, "quark" | "baidu") || started["providerId"] != provider {
        return Err("unsupported-provider");
    }
    if started["state"] != "waiting" {
        return Err("not-waiting");
    }
    let op = started["operationId"].as_str().ok_or("missing-op")?;
    if !exit_ok || stdout.len() > EXTERNAL_MAX_STDOUT_BYTES {
        return Err("invalid-process-output");
    }
    let result: Value = serde_json::from_slice(stdout).map_err(|_| "invalid-json")?;
    if result.is_null() {
        return Ok(None);
    }
    if result["ProviderId"] != provider
        || !result["Credential"].as_str().is_some_and(|s| !s.is_empty())
        || !result["CredentialKind"].is_string()
    {
        return Err("incomplete-auth");
    }
    Ok(Some(json!({
        "operationId": op,
        "credentialKind": result["CredentialKind"],
        "credential": result["Credential"],
    })))
}

/// Mirrors `desktop/tools/transfer-cloud/src/commands.rs` `authorize.complete` validation.
fn mirror_transfer_cloud_complete_check(
    started: &Value,
    payload: &Value,
) -> Result<(), &'static str> {
    if started["state"] != "waiting" {
        return Err("not-waiting");
    }
    let op_id = payload["operationId"].as_str().unwrap_or("");
    let credential = payload["credential"].as_str().unwrap_or("");
    let kind = payload["credentialKind"].as_str().unwrap_or("");
    if op_id.is_empty() || credential.is_empty() || kind.is_empty() {
        return Err("missing-required-field");
    }
    let expected_kind = if started["providerId"] == "quark" {
        "cookie"
    } else {
        "refreshToken"
    };
    if kind != expected_kind
        || credential.len() > TRANSFER_CLOUD_MAX_CREDENTIAL_BYTES
        || credential.chars().any(char::is_control)
    {
        return Err("invalid-credential-payload");
    }
    Ok(())
}

struct UnusedBackend;

impl WebBackend for UnusedBackend {
    fn navigate(&mut self, _source: &Url) -> Result<(), HostError> {
        Ok(())
    }

    fn reload(&mut self) -> Result<(), HostError> {
        Ok(())
    }

    fn apply_bounds(&mut self, _bounds: HostBounds) -> Result<(), HostError> {
        Ok(())
    }

    fn set_active(&mut self, _active: bool) -> Result<(), HostError> {
        Ok(())
    }

    fn focus(&mut self, _direction: &str) -> Result<(), HostError> {
        Ok(())
    }

    fn send_bridge_response(&mut self, _payload: &Value) -> Result<(), HostError> {
        Ok(())
    }

    fn suspend_and_release(&mut self) {}

    fn close(&mut self) {}
}

#[derive(Clone, Default)]
struct CountingBackendFactory {
    created: Arc<AtomicUsize>,
}

impl WebBackendFactory for CountingBackendFactory {
    fn create(&self, _config: BackendLaunchConfig) -> Result<Box<dyn WebBackend>, HostError> {
        self.created.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(UnusedBackend))
    }
}

#[derive(Clone, Default)]
struct RecordingLauncher {
    opened: Arc<Mutex<Vec<String>>>,
}

impl ExternalUrlLauncher for RecordingLauncher {
    fn open(&self, url: &Url) -> Result<(), HostError> {
        self.opened.lock().unwrap().push(url.as_str().to_owned());
        Ok(())
    }
}

struct FixtureCloudLoginHost {
    calls: Arc<Mutex<Vec<CloudProvider>>>,
    outcome: Result<Option<CloudAuthorizationResult>, HostError>,
}

impl FixtureCloudLoginHost {
    fn ok(result: CloudAuthorizationResult) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            outcome: Ok(Some(result)),
        }
    }

    fn cancelled() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            outcome: Ok(None),
        }
    }

    fn err(error: HostError) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            outcome: Err(error),
        }
    }
}

impl CloudLoginHost for FixtureCloudLoginHost {
    fn authorize(
        &self,
        provider: CloudProvider,
    ) -> Result<Option<CloudAuthorizationResult>, HostError> {
        self.calls.lock().unwrap().push(provider);
        self.outcome.clone()
    }
}

// ---------------------------------------------------------------------------
// 1. Wire contract parity: mpt-web <-> external.rs <-> transfer-cloud
// ---------------------------------------------------------------------------

#[test]
fn cloud_login_stdout_contract_matches_external_and_transfer_cloud() {
    let cases = [
        (
            CloudProvider::Quark,
            "quark",
            "cookie",
            FIXTURE_QUARK_COOKIE,
        ),
        (
            CloudProvider::Baidu,
            "baidu",
            "refreshToken",
            FIXTURE_BAIDU_REFRESH,
        ),
    ];

    let expected_stdout_keys: BTreeSet<&str> = ["ProviderId", "CredentialKind", "Credential"]
        .into_iter()
        .collect();
    let expected_complete_keys: BTreeSet<&str> = ["operationId", "credentialKind", "credential"]
        .into_iter()
        .collect();

    for (provider, expected_id, expected_kind, credential) in cases {
        assert_eq!(CloudProvider::parse(expected_id).unwrap(), provider);
        assert_eq!(provider.id(), expected_id);
        assert_eq!(provider.expected_credential_kind(), expected_kind);
        assert_eq!(
            parse_cli_args(["--cloud-login", expected_id]).unwrap(),
            CliCommand::CloudLogin(provider)
        );

        let result = CloudAuthorizationResult::new(provider, credential.to_owned()).unwrap();
        let stdout_line = result.to_stdout_json().unwrap();
        assert!(!stdout_line.contains('\n') && !stdout_line.contains('\r'));
        assert!(stdout_line.len() <= EXTERNAL_MAX_STDOUT_BYTES);

        let stdout_json: Value = serde_json::from_str(&stdout_line).unwrap();
        assert_eq!(object_keys(&stdout_json), expected_stdout_keys);
        assert_eq!(stdout_json["ProviderId"], expected_id);
        assert_eq!(stdout_json["CredentialKind"], expected_kind);
        assert_eq!(stdout_json["Credential"], credential);

        let parsed = parse_cloud_login_stdout(provider, &stdout_line)
            .unwrap()
            .expect("expected authorization result");
        assert_eq!(parsed, result);

        let other = match provider {
            CloudProvider::Quark => CloudProvider::Baidu,
            CloudProvider::Baidu => CloudProvider::Quark,
        };
        assert!(parse_cloud_login_stdout(other, &stdout_line).is_err());

        let args = json!({ "providerId": expected_id });
        let started = fixture_authorize_begin_response(provider);
        let stdout_with_newline = format!("{stdout_line}\n");
        let forwarded =
            mirror_external_login(&args, &started, true, stdout_with_newline.as_bytes())
                .unwrap()
                .expect("expected forwarded authorize.complete payload");
        assert_eq!(object_keys(&forwarded), expected_complete_keys);
        assert_eq!(forwarded["operationId"], FIXTURE_OPERATION_ID);
        assert_eq!(forwarded["credentialKind"], expected_kind);
        assert_eq!(forwarded["credential"], credential);

        mirror_transfer_cloud_complete_check(&started, &forwarded)
            .expect("forwarded payload must satisfy transfer-cloud authorize.complete");
    }

    // Cancellation wire format (`null`) matches across all three components.
    assert_eq!(CloudAuthorizationResult::cancelled_stdout_line(), "null");
    for provider in [CloudProvider::Quark, CloudProvider::Baidu] {
        assert_eq!(parse_cloud_login_stdout(provider, "null").unwrap(), None);
        assert_eq!(parse_cloud_login_stdout(provider, "null\n").unwrap(), None);

        let args = json!({ "providerId": provider.id() });
        let started = fixture_authorize_begin_response(provider);
        assert_eq!(
            mirror_external_login(&args, &started, true, b"null\n").unwrap(),
            None
        );
    }

    // Strict rejection of malformed, camelCase, wrong-provider, wrong-kind, or blank payloads.
    let camel_case = json!({
        "providerId": "quark",
        "credentialKind": "cookie",
        "credential": FIXTURE_QUARK_COOKIE,
    })
    .to_string();
    assert!(parse_cloud_login_stdout(CloudProvider::Quark, &camel_case).is_err());

    let wrong_kind = json!({
        "ProviderId": "quark",
        "CredentialKind": "refreshToken",
        "Credential": FIXTURE_QUARK_COOKIE,
    })
    .to_string();
    assert!(parse_cloud_login_stdout(CloudProvider::Quark, &wrong_kind).is_err());

    let blank_cred = json!({
        "ProviderId": "baidu",
        "CredentialKind": "refreshToken",
        "Credential": "   \t  ",
    })
    .to_string();
    assert!(parse_cloud_login_stdout(CloudProvider::Baidu, &blank_cred).is_err());
    assert!(CloudAuthorizationResult::new(CloudProvider::Quark, "   ".to_owned()).is_err());
    assert!(CloudAuthorizationResult::new(CloudProvider::Baidu, String::new()).is_err());

    // Documented cross-component divergences pinned on current unmodified sources:
    // 1. `external.rs` accepts a mismatched CredentialKind string (transfer-cloud & mpt-web reject).
    let args_q = json!({ "providerId": "quark" });
    let started_q = fixture_authorize_begin_response(CloudProvider::Quark);
    let ext_mismatch =
        mirror_external_login(&args_q, &started_q, true, wrong_kind.as_bytes())
            .unwrap()
            .expect("external.rs currently only checks CredentialKind.is_string()");
    assert!(mirror_transfer_cloud_complete_check(&started_q, &ext_mismatch).is_err());

    // 2. Empty stdout is Ok(None) in `mpt-web::parse_cloud_login_stdout`, Err in `external.rs`.
    assert_eq!(
        parse_cloud_login_stdout(CloudProvider::Quark, "").unwrap(),
        None
    );
    assert!(mirror_external_login(&args_q, &started_q, true, b"").is_err());

    // 3. Whitespace-only credential is rejected by `mpt-web`, accepted by `external.rs` and
    //    `transfer-cloud` (neither trims or checks non-whitespace).
    let args_b = json!({ "providerId": "baidu" });
    let started_b = fixture_authorize_begin_response(CloudProvider::Baidu);
    let spaces_only = json!({
        "ProviderId": "baidu",
        "CredentialKind": "refreshToken",
        "Credential": "   ",
    })
    .to_string();
    let ext_spaces = mirror_external_login(&args_b, &started_b, true, spaces_only.as_bytes())
        .unwrap()
        .unwrap();
    assert!(mirror_transfer_cloud_complete_check(&started_b, &ext_spaces).is_ok());

    // 4. `mpt-web` does not reject > 32768-byte credentials or ASCII control chars inside
    //    `CloudAuthorizationResult::new`, whereas `transfer-cloud` rejects both.
    let oversized = "a".repeat(TRANSFER_CLOUD_MAX_CREDENTIAL_BYTES + 1);
    let oversized_res =
        CloudAuthorizationResult::new(CloudProvider::Baidu, oversized.clone()).unwrap();
    let oversized_json = oversized_res.to_stdout_json().unwrap();
    let ext_oversized =
        mirror_external_login(&args_b, &started_b, true, oversized_json.as_bytes())
            .unwrap()
            .unwrap();
    assert!(mirror_transfer_cloud_complete_check(&started_b, &ext_oversized).is_err());

    let with_ctrl = format!("{FIXTURE_BAIDU_REFRESH}\u{0007}");
    let ctrl_res = CloudAuthorizationResult::new(CloudProvider::Baidu, with_ctrl).unwrap();
    let ctrl_json = ctrl_res.to_stdout_json().unwrap();
    let ext_ctrl = mirror_external_login(&args_b, &started_b, true, ctrl_json.as_bytes())
        .unwrap()
        .unwrap();
    assert!(mirror_transfer_cloud_complete_check(&started_b, &ext_ctrl).is_err());

    // Non-zero exit code with `null` stdout must be treated as failure, not cancellation.
    assert!(mirror_external_login(&args_q, &started_q, false, b"null\n").is_err());

    // `authorize.begin` in state "blocked" must not proceed to login.
    let blocked = json!({
        "operationId": FIXTURE_OPERATION_ID,
        "providerId": "quark",
        "state": "blocked",
    });
    assert!(mirror_external_login(&args_q, &blocked, true, b"null\n").is_err());
}

// ---------------------------------------------------------------------------
// 2. Manager authorize_cloud flow: success, cancellation, failure, mismatch
// ---------------------------------------------------------------------------

#[test]
fn manager_authorize_cloud_covers_both_providers_cancel_failure_and_mismatch() {
    let factory = CountingBackendFactory::default();
    let launcher = RecordingLauncher::default();
    let clock = ManualClock::new();
    let mgr = WebHostManager::new(factory.clone(), launcher.clone(), clock);

    // Quark success
    let quark_res =
        CloudAuthorizationResult::new(CloudProvider::Quark, FIXTURE_QUARK_COOKIE.to_owned())
            .unwrap();
    let quark_host = FixtureCloudLoginHost::ok(quark_res.clone());
    let got_q = mgr
        .authorize_cloud(&quark_host, CloudProvider::Quark)
        .unwrap()
        .expect("expected quark result");
    assert_eq!(got_q.provider_id(), "quark");
    assert_eq!(got_q.credential_kind(), "cookie");
    assert_eq!(got_q.credential(), FIXTURE_QUARK_COOKIE);
    assert_eq!(*quark_host.calls.lock().unwrap(), vec![CloudProvider::Quark]);

    // Baidu success
    let baidu_res =
        CloudAuthorizationResult::new(CloudProvider::Baidu, FIXTURE_BAIDU_REFRESH.to_owned())
            .unwrap();
    let baidu_host = FixtureCloudLoginHost::ok(baidu_res);
    let got_b = mgr
        .authorize_cloud(&baidu_host, CloudProvider::Baidu)
        .unwrap()
        .expect("expected baidu result");
    assert_eq!(got_b.provider_id(), "baidu");
    assert_eq!(got_b.credential_kind(), "refreshToken");
    assert_eq!(got_b.credential(), FIXTURE_BAIDU_REFRESH);
    assert_eq!(*baidu_host.calls.lock().unwrap(), vec![CloudProvider::Baidu]);

    // Cancellation for both providers
    let cancel_host = FixtureCloudLoginHost::cancelled();
    assert_eq!(
        mgr.authorize_cloud(&cancel_host, CloudProvider::Quark)
            .unwrap(),
        None
    );
    assert_eq!(
        mgr.authorize_cloud(&cancel_host, CloudProvider::Baidu)
            .unwrap(),
        None
    );

    // Failure redacts any private payload embedded in the error message
    let fail_host = FixtureCloudLoginHost::err(HostError::cloud_login(format!(
        "login failed: __puus={FIXTURE_QUARK_PUUS} refresh_token={FIXTURE_BAIDU_REFRESH} \
         callback={}",
        baidu_callback_url("https://api.oplist.org/", BAIDU_DRIVER_TXT, FIXTURE_BAIDU_REFRESH)
    )));
    let err = mgr
        .authorize_cloud(&fail_host, CloudProvider::Baidu)
        .unwrap_err();
    assert_eq!(err.phase(), "cloud-login-failed");
    let err_text = err.message();
    assert!(!err_text.contains(FIXTURE_QUARK_PUUS));
    assert!(!err_text.contains(FIXTURE_BAIDU_REFRESH));
    assert!(!err_text.contains("eyJ"));

    // Cross-provider mismatch rejected in both directions without leaking credentials
    let mismatch_q = mgr
        .authorize_cloud(&baidu_host, CloudProvider::Quark)
        .unwrap_err();
    assert_eq!(mismatch_q.phase(), "cloud-login-failed");
    assert!(!mismatch_q.message().contains(FIXTURE_BAIDU_REFRESH));

    let mismatch_b = mgr
        .authorize_cloud(&quark_host, CloudProvider::Baidu)
        .unwrap_err();
    assert_eq!(mismatch_b.phase(), "cloud-login-failed");
    assert!(!mismatch_b.message().contains(FIXTURE_QUARK_PUUS));

    // Cloud login must never spawn a persistent web backend or launch the OS browser.
    assert_eq!(factory.created.load(Ordering::SeqCst), 0);
    assert!(launcher.opened.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// 3. CLI contract, provider seeds, privacy boundary, zero privileges, cleanup
// ---------------------------------------------------------------------------

#[test]
fn cloud_login_cli_isolation_privileges_and_ephemeral_profile() {
    assert_eq!(QUARK_LOGIN_URL, "https://pan.quark.cn/");
    assert_eq!(
        BAIDU_OPENLIST_REQUEST_URL,
        "https://api.oplist.org/baiduyun/requests?server_use=true&driver_txt=baiduyun_go"
    );
    assert_eq!(BAIDU_CALLBACK_HOST, "api.oplist.org");
    assert_eq!(BAIDU_DRIVER_TXT, "baiduyun_go");
    assert_eq!(BAIDU_HTTP_TIMEOUT, Duration::from_secs(30));

    assert_eq!(
        CloudProvider::Quark.window_title(),
        "连接夸克网盘 · MyPowerTools"
    );
    assert_eq!(
        CloudProvider::Baidu.window_title(),
        "连接百度网盘 · MyPowerTools"
    );
    assert!(CloudProvider::Quark.initial_cookies().is_empty());
    let baidu_seeds = CloudProvider::Baidu.initial_cookies();
    assert_eq!(baidu_seeds.len(), 2);
    assert!(baidu_seeds.iter().all(|c| c.secure && c.domain == BAIDU_CALLBACK_HOST && c.path == "/"));
    assert!(
        baidu_seeds
            .iter()
            .any(|c| c.name == "server_use" && c.value == "true")
    );
    assert!(
        baidu_seeds
            .iter()
            .any(|c| c.name == "driver_txt" && c.value == BAIDU_DRIVER_TXT)
    );

    // Unsupported providers and extra flags rejected.
    for bad_args in [
        vec!["--cloud-login"],
        vec!["--cloud-login", "dropbox"],
        vec!["--cloud-login", ""],
        vec!["--cloud-login", "quark", "--pinned"],
        vec!["--cloud-login", "baidu", "--allow-privilege", "bridge"],
        vec!["--cloud-login", "quark", "--allow-external-fallback"],
        vec!["--tool", "t", "--source", "https://example.test/", "--parent-pid", "99999", "--cloud-login", "quark"],
    ] {
        assert!(parse_cli_args(bad_args.clone()).is_err(), "expected error for {bad_args:?}");
    }

    // Cloud login privacy boundary is strictly ephemeral and isolated.
    let boundary = PrivacyBoundary::for_cloud_login();
    assert_eq!(boundary.surface_kind, SurfaceKind::CloudLogin);
    assert!(boundary.non_persistent_store);
    assert!(boundary.persistent_profile_dir.is_none());
    assert!(boundary.strip_referer_on_cross_origin);
    assert!(boundary.isolate_from_other_tools);
    assert!(boundary.redact_logs);

    let root = TempDir::new("mpt-b06-cloud-boundary");
    let tool_cloud_boundary =
        PrivacyBoundary::for_tool(root.path(), "WebView2", "cloud", SurfaceKind::CloudLogin)
            .unwrap();
    assert_eq!(tool_cloud_boundary, boundary);

    // Every opt-in privilege is stripped for cloud login, and hostObjects is never allowed.
    let mut all_privs = WebPrivileges::none();
    for name in [
        "bridge",
        "camera",
        "microphone",
        "geolocation",
        "notifications",
        "clipboard-read",
        "downloads",
        "context-menu",
        "dev-tools",
        "autofill",
        "password-autosave",
        "script-dialogs",
        "external-drop",
        "manual-navigation",
    ] {
        all_privs.grant_by_name(name).unwrap();
    }
    assert!(all_privs.has_any());
    assert!(!all_privs.host_objects_allowed());
    assert!(all_privs.grant_by_name("hostObjects").is_err());
    let effective = all_privs.effective_for(SurfaceKind::CloudLogin);
    assert_eq!(effective, WebPrivileges::none());
    assert!(!effective.has_any());

    // External browser fallback is permanently denied for cloud login.
    assert!(
        ExternalFallbackPolicy::evaluate(
            SurfaceKind::CloudLogin,
            true,
            &Url::parse(QUARK_LOGIN_URL).unwrap(),
        )
        .is_err()
    );

    // Two ephemeral profiles under the same base dir are distinct and removed on drop.
    let (path_a, path_b) = {
        let guard_a = EphemeralProfileGuard::create_under(root.path()).unwrap();
        let guard_b = EphemeralProfileGuard::create_under(root.path()).unwrap();
        let a = guard_a.path().to_path_buf();
        let b = guard_b.path().to_path_buf();
        assert_ne!(a, b);
        assert!(a.starts_with(root.path().join("CloudLogin")));
        assert!(b.starts_with(root.path().join("CloudLogin")));
        assert!(a.exists() && b.exists());
        fs::write(a.join("cookies.sqlite"), b"fixture").unwrap();
        fs::write(b.join("cookies.sqlite"), b"fixture").unwrap();
        (a, b)
    };
    assert!(!path_a.exists());
    assert!(!path_b.exists());
}

// ---------------------------------------------------------------------------
// 4. Unexpected origin rejection & callback validation
// ---------------------------------------------------------------------------

#[test]
fn unexpected_origins_and_bad_callbacks_are_rejected_without_leaking_urls() {
    // OpenList Baidu authorization URL validation and qrcode=1 decoration.
    let openapi_ok = json!({
        "text": "https://openapi.baidu.com/oauth/2.0/authorize?client_id=fixture&scope=netdisk&qrcode=0"
    });
    let decorated =
        parse_baidu_login_url_from_openlist(openapi_ok.to_string().as_bytes()).unwrap();
    assert_eq!(decorated.scheme(), "https");
    assert_eq!(decorated.host_str(), Some("openapi.baidu.com"));
    assert_eq!(
        decorated
            .query_pairs()
            .filter(|(k, _)| k == "qrcode")
            .map(|(_, v)| v.into_owned())
            .collect::<Vec<_>>(),
        vec!["1".to_owned()]
    );
    assert_eq!(
        decorated
            .query_pairs()
            .find(|(k, _)| k == "scope")
            .map(|(_, v)| v.into_owned())
            .as_deref(),
        Some("netdisk")
    );

    let passport_ok =
        validate_and_decorate_baidu_login_url("https://passport.baidu.com/v2/api/?login").unwrap();
    assert_eq!(passport_ok.host_str(), Some("passport.baidu.com"));
    assert!(passport_ok.query_pairs().any(|(k, v)| k == "qrcode" && v == "1"));

    let secret_query = "CLIENT_SECRET_LEAK_GUARD_42";
    for bad_login_url in [
        format!("http://openapi.baidu.com/oauth/2.0/authorize?client_secret={secret_query}"),
        format!("https://evil.example/oauth/2.0/authorize?client_secret={secret_query}"),
        format!(
            "https://openapi.baidu.com.evil.example/oauth/2.0/authorize?client_secret={secret_query}"
        ),
        format!(
            "https://user:{secret_query}@openapi.baidu.com/oauth/2.0/authorize?client_id=fixture"
        ),
        format!("https://openapi.baidu.com:8443/oauth/2.0/authorize?client_secret={secret_query}"),
        format!("https://passport.baidu.com:9443/v2/api/?client_secret={secret_query}"),
        format!("ftp://openapi.baidu.com/oauth?secret={secret_query}"),
        format!("file:///tmp/{secret_query}.html"),
        format!("javascript:void('{secret_query}')"),
    ] {
        let body = json!({ "text": bad_login_url }).to_string();
        let err = parse_baidu_login_url_from_openlist(body.as_bytes()).unwrap_err();
        assert_eq!(err.phase(), "cloud-login-failed");
        assert!(!err.message().contains(secret_query));
        assert!(!err.message().contains("evil.example"));
    }

    // Oversized / invalid JSON / missing text responses fail without echoing body.
    let oversized = vec![b'x'; MAX_OPENLIST_RESPONSE_BYTES + 1];
    assert!(parse_baidu_login_url_from_openlist(&oversized).is_err());
    let bad_json = format!("not-json-{secret_query}");
    let bad_json_err = parse_baidu_login_url_from_openlist(bad_json.as_bytes()).unwrap_err();
    assert!(!bad_json_err.message().contains(secret_query));
    let missing_text = json!({ "other": secret_query }).to_string();
    let missing_err = parse_baidu_login_url_from_openlist(missing_text.as_bytes()).unwrap_err();
    assert!(!missing_err.message().contains(secret_query));

    // Baidu callback origin & port rules.
    let valid_cb =
        baidu_callback_url("https://api.oplist.org/", BAIDU_DRIVER_TXT, FIXTURE_BAIDU_REFRESH);
    assert_eq!(
        baidu_refresh_token(&valid_cb).as_deref(),
        Some(FIXTURE_BAIDU_REFRESH)
    );
    let default_port_cb = baidu_callback_url(
        "https://api.oplist.org:443/",
        BAIDU_DRIVER_TXT,
        FIXTURE_BAIDU_REFRESH,
    );
    assert_eq!(
        baidu_refresh_token(&default_port_cb).as_deref(),
        Some(FIXTURE_BAIDU_REFRESH)
    );
    let encoded_frag = baidu_fragment(BAIDU_DRIVER_TXT, FIXTURE_BAIDU_REFRESH)
        .replace('=', "%3D")
        .replace('+', "%2B")
        .replace('/', "%2F");
    assert_eq!(
        baidu_refresh_token(&format!("https://api.oplist.org/#{encoded_frag}")).as_deref(),
        Some(FIXTURE_BAIDU_REFRESH)
    );

    match classify_cloud_navigation(CloudProvider::Baidu, &valid_cb) {
        CloudNavigationAction::Complete(result) => {
            assert_eq!(result.provider_id(), "baidu");
            assert_eq!(result.credential_kind(), "refreshToken");
            assert_eq!(result.credential(), FIXTURE_BAIDU_REFRESH);
        }
        other => panic!("expected Complete for valid Baidu callback, got {other:?}"),
    }
    // Quark login must never complete from a Baidu OAuth callback.
    assert_eq!(
        classify_cloud_navigation(CloudProvider::Quark, &valid_cb),
        CloudNavigationAction::Allow
    );

    for bad_origin in [
        "http://api.oplist.org/",
        "https://evil.example/",
        "https://api.oplist.org.evil.example/",
        "https://api.oplist.org:444/",
        "https://user:pw@api.oplist.org/",
        "https://api.oplist.org/callback",
    ] {
        let candidate = baidu_callback_url(bad_origin, BAIDU_DRIVER_TXT, FIXTURE_BAIDU_REFRESH);
        assert_eq!(
            baidu_refresh_token(&candidate),
            None,
            "callback origin must be rejected: {bad_origin}"
        );
    }

    // Non-HTTPS, embedded userinfo, and invalid URLs are cancelled for both providers.
    for provider in [CloudProvider::Quark, CloudProvider::Baidu] {
        for bad_nav in [
            "http://pan.quark.cn/",
            "http://api.oplist.org/",
            "ftp://pan.quark.cn/file",
            "file:///etc/passwd",
            "javascript:void(0)",
            "https://user:FIXTURE_PW@pan.quark.cn/",
            "https://user@openapi.baidu.com/",
            "not a valid url",
        ] {
            assert_eq!(
                classify_cloud_navigation(provider, bad_nav),
                CloudNavigationAction::Cancel,
                "expected Cancel for {provider:?} -> {bad_nav}"
            );
        }
    }

    // Invalid Baidu callback payloads fail without leaking tokens or fragments.
    let bad_driver = baidu_callback_url("https://api.oplist.org/", "quarkyun_go", FIXTURE_BAIDU_REFRESH);
    let whitespace_tok = baidu_callback_url("https://api.oplist.org/", BAIDU_DRIVER_TXT, "   ");
    let non_string_tok = format!(
        "https://api.oplist.org/#{}",
        encode_base64(br#"{"driver_txt":"baiduyun_go","refresh_token":12345}"#)
    );
    let missing_driver = format!(
        "https://api.oplist.org/#{}",
        encode_base64(format!(r#"{{"refresh_token":"{FIXTURE_BAIDU_REFRESH}"}}"#).as_bytes())
    );
    for bad_cb in [
        bad_driver,
        whitespace_tok,
        non_string_tok,
        missing_driver,
        "https://api.oplist.org/#not-base64".to_owned(),
        "https://api.oplist.org/#%ZZ".to_owned(),
        "https://api.oplist.org/#e30=".to_owned(),
        "https://api.oplist.org/#bnVsbA==".to_owned(),
    ] {
        assert_eq!(baidu_refresh_token(&bad_cb), None);
        match classify_cloud_navigation(CloudProvider::Baidu, &bad_cb) {
            CloudNavigationAction::Failed(msg) => {
                assert!(!msg.contains(FIXTURE_BAIDU_REFRESH));
                assert!(!msg.contains("api.oplist.org"));
                assert!(!msg.contains("eyJ"));
            }
            other => panic!("expected Failed for invalid callback, got {other:?}"),
        }
    }

    // Quark cookie validation requires non-empty __puus and rejects header injection.
    assert_eq!(
        extract_quark_cookie(&[
            ("session".to_owned(), "fixture_sid_123".to_owned()),
            ("__puus".to_owned(), FIXTURE_QUARK_PUUS.to_owned()),
        ])
        .as_deref(),
        Some(FIXTURE_QUARK_COOKIE)
    );
    for invalid_cookies in [
        vec![("session".to_owned(), "only-session".to_owned())],
        vec![("__puus".to_owned(), String::new())],
        vec![("__puus".to_owned(), "   ".to_owned())],
        vec![(String::new(), "val".to_owned()), ("__puus".to_owned(), "ok".to_owned())],
        vec![("__puus".to_owned(), "tok;evil=1".to_owned())],
        vec![("__puus".to_owned(), "tok\r\nInject: 1".to_owned())],
        vec![("bad=name".to_owned(), "1".to_owned()), ("__puus".to_owned(), "ok".to_owned())],
    ] {
        assert_eq!(extract_quark_cookie(&invalid_cookies), None);
    }

    // Managed-surface OriginPolicy rejects spoofed origins without leaking query/fragment/userinfo.
    let trusted = Url::parse("https://pan.quark.cn/").unwrap();
    let policy = OriginPolicy::normalize_with_source(&trusted, &[]).unwrap();
    let evil = format!(
        "https://user:{FIXTURE_QUARK_PUUS}@pan.quark.cn.evil.example/cb?token={FIXTURE_BAIDU_REFRESH}#frag_{FIXTURE_BDUSS}"
    );
    assert!(!policy.is_navigation_allowed(&Url::parse(&evil).unwrap(), false));
    assert!(!policy.is_bridge_origin_allowed(&Url::parse("https://evil.example/").unwrap()));
    let reject_err = policy.reject_error(&evil);
    assert_eq!(reject_err.phase(), "origin-not-allowed");
    for secret in [FIXTURE_QUARK_PUUS, FIXTURE_BAIDU_REFRESH, FIXTURE_BDUSS] {
        assert!(!reject_err.message().contains(secret));
    }
}

// ---------------------------------------------------------------------------
// 5. No private payload in log fields, Debug/Display, or host state events
// ---------------------------------------------------------------------------

#[test]
fn private_payloads_are_redacted_across_logs_errors_debug_and_events() {
    let quark =
        CloudAuthorizationResult::new(CloudProvider::Quark, FIXTURE_QUARK_COOKIE.to_owned())
            .unwrap();
    let baidu =
        CloudAuthorizationResult::new(CloudProvider::Baidu, FIXTURE_BAIDU_REFRESH.to_owned())
            .unwrap();

    assert_eq!(format!("{quark}"), "Cloud authorization: quark, credential hidden");
    assert_eq!(format!("{quark:?}"), "Cloud authorization: quark, credential hidden");
    assert_eq!(format!("{baidu}"), "Cloud authorization: baidu, credential hidden");
    assert_eq!(format!("{baidu:?}"), "Cloud authorization: baidu, credential hidden");
    assert!(!format!("{quark:?}").contains(FIXTURE_QUARK_PUUS));
    assert!(!format!("{baidu:?}").contains(FIXTURE_BAIDU_REFRESH));

    let quark_stdout = quark.to_stdout_json().unwrap();
    let baidu_stdout = baidu.to_stdout_json().unwrap();
    let complete_json = json!({
        "operationId": FIXTURE_OPERATION_ID,
        "credentialKind": "refreshToken",
        "credential": FIXTURE_BAIDU_REFRESH,
    })
    .to_string();
    let callback_url =
        baidu_callback_url("https://api.oplist.org/", BAIDU_DRIVER_TXT, FIXTURE_BAIDU_REFRESH);
    let encoded_fragment = callback_url.split_once('#').unwrap().1;

    let combined_log = format!(
        "stdout_q={quark_stdout} stdout_b={baidu_stdout} complete={complete_json} \
         kv:__puus={FIXTURE_QUARK_PUUS}; BDUSS={FIXTURE_BDUSS}; STOKEN={FIXTURE_STOKEN}; \
         refresh_token={FIXTURE_BAIDU_REFRESH}; Authorization: Bearer {FIXTURE_BEARER}; \
         callback={callback_url} mpt://cloud/FIXTURE_CLOUD_CODE_123 mpt://pair/FIXTURE_PAIR_CODE_456"
    );

    let redacted = redact_secrets(&combined_log);
    for secret in [
        FIXTURE_QUARK_PUUS,
        FIXTURE_BAIDU_REFRESH,
        FIXTURE_BDUSS,
        FIXTURE_STOKEN,
        FIXTURE_BEARER,
        encoded_fragment,
        "FIXTURE_CLOUD_CODE_123",
        "FIXTURE_PAIR_CODE_456",
    ] {
        assert!(!redacted.contains(secret), "secret leaked in redacted log: {secret}");
    }
    assert!(redacted.contains("\"ProviderId\":\"quark\""));
    assert!(redacted.contains("\"CredentialKind\":\"cookie\""));
    assert!(redacted.contains("\"ProviderId\":\"baidu\""));
    assert!(redacted.contains("\"CredentialKind\":\"refreshToken\""));
    assert!(redacted.contains("Bearer ****"));
    assert!(redacted.contains("https://api.oplist.org/#****"));
    assert!(redacted.contains("mpt://connection/****"));

    // HostEvent::state scrubs secrets before serialization and frame validation.
    let pid = std::process::id();
    let event = HostEvent::state(pid, SurfaceState::Failed, &combined_log, "cloud-login-failed");
    let mut wire = Vec::new();
    event.write_line(&mut wire).unwrap();
    let wire_line = std::str::from_utf8(&wire).unwrap().trim();
    for secret in [
        FIXTURE_QUARK_PUUS,
        FIXTURE_BAIDU_REFRESH,
        FIXTURE_BDUSS,
        FIXTURE_STOKEN,
        FIXTURE_BEARER,
        encoded_fragment,
    ] {
        assert!(!wire_line.contains(secret), "secret leaked in HostEvent: {secret}");
    }
    let parsed_event = HostEvent::parse_and_validate(wire_line, pid).unwrap();
    let HostEventPayload::State { message, phase, .. } = parsed_event.payload else {
        panic!("expected State event payload");
    };
    assert_eq!(phase, "cloud-login-failed");
    assert!(!message.contains(FIXTURE_QUARK_PUUS));
    assert!(!message.contains(FIXTURE_BAIDU_REFRESH));

    // Malformed stdout parse error must not echo raw credential material.
    let bad_stdout = format!("{{\"ProviderId\":\"quark\",\"Credential\":\"{FIXTURE_QUARK_PUUS}");
    let parse_err = parse_cloud_login_stdout(CloudProvider::Quark, &bad_stdout).unwrap_err();
    assert!(!parse_err.message().contains(FIXTURE_QUARK_PUUS));

    // HostError constructors redact embedded secrets immediately.
    let origin_err = HostError::origin_not_allowed(format!(
        "denied __puus={FIXTURE_QUARK_PUUS} refresh_token={FIXTURE_BAIDU_REFRESH}"
    ));
    assert!(!origin_err.message().contains(FIXTURE_QUARK_PUUS));
    assert!(!format!("{origin_err}").contains(FIXTURE_BAIDU_REFRESH));

    // URL log sanitization strips userinfo, query strings, and fragments.
    assert_eq!(
        sanitize_url_for_log(&format!(
            "https://user:{FIXTURE_QUARK_PUUS}@openapi.baidu.com:8443/oauth/2.0/authorize?token={FIXTURE_BAIDU_REFRESH}#frag"
        )),
        "https://openapi.baidu.com:8443/oauth/2.0/authorize"
    );
    assert_eq!(
        sanitize_url_for_log("file:///tmp/fixture/secret.html"),
        "file:///<redacted-path>"
    );
    assert_eq!(sanitize_url_for_log("not-a-url"), "<invalid-url>");
}
