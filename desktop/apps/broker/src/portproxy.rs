//! One-time approved ADB `portproxy` executor and two-step consent IPC caller.
//!
//! Port of `MyPowerTools.Broker/AdbPortProxyApproval.cs`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::audit::AuditLog;
use crate::brokers::{
    NetworkBroker, NetworkBrokerBackend, PortProxyRule, WindowsNetworkBroker, is_safe_address_token,
};
use crate::json_util::{has_exact_keys, parse_strict_object};
use crate::protected::{
    contains_reparse_point, contains_reparse_point_within, ensure_no_reparse_point, fixed_hex_eq,
    is_gui_pe_executable, is_hex, is_reparse_point, is_trusted_broker, local_app_data_dir,
    normalize_lexical, paths_equal, reject_device_or_ads_path, rename_no_replace,
    resolve_broker_executable, sha256_bytes, sha256_file, try_delete_file, write_new_file_synced,
};
use crate::time_util::{Timestamp, random_hex_token, validate_request_lifetime};

const MODULE_ID: &str = "adb-forwarder";
const MAX_REQUEST_BYTES: u64 = 64 * 1024;
const GLOBAL_MUTEX_NAME: &str = r"Global\MyPowerTools.AdbPortProxyApproval.v1";
const EXECUTION_DEADLINE: Duration = Duration::from_secs(70);
const ROLLBACK_DEADLINE: Duration = Duration::from_secs(20);
const MUTEX_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbPortProxyPrecondition {
    pub listen_address: String,
    pub listen_port: i32,
    pub exists: bool,
    pub connect_address: String,
    pub connect_port: i32,
}

/// Captures, canonicalizes, and hashes `portproxy` listener preconditions.
pub struct AdbPortProxyPreState;

impl AdbPortProxyPreState {
    pub fn capture(
        requested_rules: &[PortProxyRule],
        current_rules: &[PortProxyRule],
    ) -> Result<Vec<AdbPortProxyPrecondition>, String> {
        let mut listeners: Vec<(String, i32)> = Vec::with_capacity(requested_rules.len());
        let mut seen = HashSet::new();
        for rule in requested_rules {
            let key = (
                Self::normalize_address(&rule.listen_address),
                rule.listen_port,
            );
            if !seen.insert(key.clone()) {
                return Err(
                    "Each approval request must target a unique listen address and port."
                        .to_owned(),
                );
            }
            listeners.push(key);
        }
        listeners.sort();

        let mut result = Vec::with_capacity(listeners.len());
        for (addr, port) in listeners {
            let matches: Vec<&PortProxyRule> = current_rules
                .iter()
                .filter(|rule| {
                    Self::normalize_address(&rule.listen_address) == addr
                        && rule.listen_port == port
                })
                .collect();
            if matches.len() > 1 {
                return Err(format!(
                    "Portproxy returned duplicate rules for {addr}:{port}."
                ));
            }
            if let Some(m) = matches.first() {
                result.push(AdbPortProxyPrecondition {
                    listen_address: addr,
                    listen_port: port,
                    exists: true,
                    connect_address: Self::normalize_address(&m.connect_address),
                    connect_port: m.connect_port,
                });
            } else {
                result.push(AdbPortProxyPrecondition {
                    listen_address: addr,
                    listen_port: port,
                    exists: false,
                    connect_address: String::new(),
                    connect_port: 0,
                });
            }
        }
        Ok(result)
    }

    pub fn hash(preconditions: &[AdbPortProxyPrecondition]) -> String {
        let mut sorted: Vec<(&AdbPortProxyPrecondition, String)> = preconditions
            .iter()
            .map(|p| (p, Self::normalize_address(&p.listen_address)))
            .collect();
        sorted.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.listen_port.cmp(&b.0.listen_port))
        });

        let mut canonical = String::new();
        for (item, norm_listen) in sorted {
            let exists_char = if item.exists { '1' } else { '0' };
            let norm_connect = if item.exists {
                Self::normalize_address(&item.connect_address)
            } else {
                String::new()
            };
            let connect_port = if item.exists { item.connect_port } else { 0 };
            canonical.push_str(&format!(
                "{norm_listen}|{}|{exists_char}|{norm_connect}|{connect_port}\n",
                item.listen_port
            ));
        }
        sha256_bytes(canonical.as_bytes())
    }

    pub fn equivalent(
        left: &[AdbPortProxyPrecondition],
        right: &[AdbPortProxyPrecondition],
    ) -> bool {
        Self::hash(left) == Self::hash(right)
    }

    pub fn normalize_address(value: &str) -> String {
        let trimmed = value.trim();
        match trimmed.parse::<IpAddr>() {
            Ok(ip) => ip.to_string().to_ascii_lowercase(),
            Err(_) => trimmed.to_ascii_lowercase(),
        }
    }
}

/// Injectable execution context for production and isolated tests.
pub struct AdbPortProxyApprovalExecutionContext {
    pub network: Arc<dyn NetworkBrokerBackend>,
    pub broker_executable_path: PathBuf,
    pub broker_path_trusted: bool,
    pub request_root: PathBuf,
    pub now: Timestamp,
    pub require_windows: bool,
    pub use_named_mutex: bool,
    pub reparse_stop_root: Option<PathBuf>,
    pub mutex_name: String,
}

impl AdbPortProxyApprovalExecutionContext {
    pub fn create_default() -> Result<Self, String> {
        let executable = crate::protected::current_executable_path()?;
        let trusted = is_trusted_broker(&executable).is_ok();
        let request_root = local_app_data_dir()
            .ok_or_else(|| "Windows LocalAppData directory is unavailable.".to_owned())?
            .join("MyPowerTools")
            .join("broker-requests");
        Ok(Self {
            network: Arc::new(WindowsNetworkBroker),
            broker_executable_path: executable,
            broker_path_trusted: trusted,
            request_root,
            now: Timestamp::now_utc(),
            require_windows: true,
            use_named_mutex: true,
            reparse_stop_root: None,
            mutex_name: GLOBAL_MUTEX_NAME.to_owned(),
        })
    }
}

struct ClaimFileGuard(PathBuf);
impl Drop for ClaimFileGuard {
    fn drop(&mut self) {
        try_delete_file(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortProxyAction {
    Ensure,
    Remove,
}

enum RollbackEntry {
    Remove(PortProxyRule),
    Apply(PortProxyRule),
}

pub struct AdbPortProxyApprovalExecutor;

impl AdbPortProxyApprovalExecutor {
    /// Executes a one-time approved `portproxy` request.
    ///
    /// Exit codes match legacy `MyPowerTools.ElevatedBroker`:
    /// `0` applied, `10` noop, `1` execution/rollback failure, `2` invalid request,
    /// `3` claimed/busy/prestate-drift/conflict, `4` non-Windows or untrusted broker.
    pub fn execute(
        args: &[String],
        audit: &AuditLog,
        context: &AdbPortProxyApprovalExecutionContext,
    ) -> i32 {
        if context.require_windows && !cfg!(windows) {
            return 4;
        }
        if !context.broker_path_trusted {
            return 4;
        }

        let request_path = get_option_ci(args, "--request-file");
        let token = get_option_ci(args, "--token").unwrap_or("");
        let expected_digest = get_option_ci(args, "--digest").unwrap_or("");
        let expected_broker_hash = get_option_ci(args, "--broker-sha256").unwrap_or("");

        let Some(request_path) = request_path.filter(|s| !s.trim().is_empty()) else {
            return 2;
        };
        if !is_hex(token, 32) || !is_hex(expected_digest, 64) || !is_hex(expected_broker_hash, 64) {
            return 2;
        }

        let req_path = Path::new(request_path);
        if !req_path.is_absolute() || reject_device_or_ads_path(req_path).is_err() {
            return 2;
        }
        let full_path = normalize_lexical(req_path);
        let request_root = normalize_lexical(&context.request_root);
        let expected_path = request_root.join(format!("{token}.json"));

        if !paths_equal(&full_path, &expected_path) || !full_path.is_file() {
            return 2;
        }
        let root_has_reparse = match &context.reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &request_root),
            None => contains_reparse_point(&request_root),
        };
        if root_has_reparse || is_reparse_point(&full_path) {
            return 2;
        }

        let claim_nonce = random_hex_token(16).unwrap_or_else(|_| "0000000000000000".to_owned());
        let claim_path = request_root.join(format!(
            "{token}.{}.{claim_nonce}.claimed",
            std::process::id()
        ));
        if rename_no_replace(&full_path, &claim_path).is_err() {
            return 3;
        }
        let _claim_guard = ClaimFileGuard(claim_path.clone());

        if is_reparse_point(&claim_path) {
            return 2;
        }

        let content_bytes = match read_bounded_exclusive(&claim_path, MAX_REQUEST_BYTES) {
            Ok(bytes) => bytes,
            Err(_) => return 2,
        };
        let actual_digest = sha256_bytes(&content_bytes);
        if !fixed_hex_eq(&actual_digest, expected_digest) {
            return 2;
        }
        let content = match std::str::from_utf8(&content_bytes) {
            Ok(text) => text.strip_prefix('\u{feff}').unwrap_or(text),
            Err(_) => return 2,
        };

        let root = match parse_strict_object(content, 8) {
            Ok(obj) => obj,
            Err(_) => return 2,
        };

        const EXPECTED_ROOT_KEYS: &[&str] = &[
            "schemaVersion",
            "token",
            "moduleId",
            "createdAt",
            "expiresAt",
            "action",
            "rules",
            "preconditions",
            "preStateSha256",
            "broker",
        ];
        if !has_exact_keys(&root, EXPECTED_ROOT_KEYS) {
            return 2;
        }
        if root.get("schemaVersion").and_then(Value::as_i64) != Some(2)
            || root.get("token").and_then(Value::as_str) != Some(token)
            || root.get("moduleId").and_then(Value::as_str) != Some(MODULE_ID)
        {
            return 2;
        }

        if !validate_broker_identity(&root, &context.broker_executable_path, expected_broker_hash) {
            return 4;
        }

        let created = match root
            .get("createdAt")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
        {
            Some(ts) => ts,
            None => return 2,
        };
        let expires = match root
            .get("expiresAt")
            .and_then(Value::as_str)
            .and_then(Timestamp::parse_rfc3339)
        {
            Some(ts) => ts,
            None => return 2,
        };
        if !validate_request_lifetime(created, expires, context.now, 30, Some(360), 300) {
            return 2;
        }

        let requested_rules = match parse_rules(root.get("rules")) {
            Some(rules) => rules,
            None => return 2,
        };
        let preconditions = match parse_preconditions(root.get("preconditions")) {
            Some(items) => items,
            None => return 2,
        };
        let expected_pre_hash = root
            .get("preStateSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !validate_rules(&requested_rules)
            || preconditions.len() != requested_rules.len()
            || !is_hex(expected_pre_hash, 64)
            || !fixed_hex_eq(
                &AdbPortProxyPreState::hash(&preconditions),
                expected_pre_hash,
            )
        {
            return 2;
        }

        let action = match root.get("action").and_then(Value::as_str) {
            Some(s) if s.eq_ignore_ascii_case("Ensure") => PortProxyAction::Ensure,
            Some(s) if s.eq_ignore_ascii_case("Remove") => PortProxyAction::Remove,
            _ => return 2,
        };

        #[cfg(windows)]
        let _mutex_guard = if context.use_named_mutex {
            match crate::win_native::NamedMutexGuard::acquire(&context.mutex_name, MUTEX_WAIT) {
                Ok(guard) => Some(guard),
                Err(_) => return 3,
            }
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = MUTEX_WAIT;

        Self::execute_changes(
            context,
            audit,
            token,
            action,
            &requested_rules,
            &preconditions,
            expected_pre_hash,
        )
    }

    fn execute_changes(
        context: &AdbPortProxyApprovalExecutionContext,
        audit: &AuditLog,
        token: &str,
        action: PortProxyAction,
        requested_rules: &[PortProxyRule],
        preconditions: &[AdbPortProxyPrecondition],
        expected_pre_hash: &str,
    ) -> i32 {
        let deadline = Instant::now() + EXECUTION_DEADLINE;
        let current = match context.network.list_port_proxy_rules() {
            Ok(rules) => rules,
            Err(_) => return 1,
        };
        let actual_preconditions = match AdbPortProxyPreState::capture(requested_rules, &current) {
            Ok(p) => p,
            Err(_) => return 3,
        };
        if !fixed_hex_eq(
            &AdbPortProxyPreState::hash(&actual_preconditions),
            expected_pre_hash,
        ) || !AdbPortProxyPreState::equivalent(&actual_preconditions, preconditions)
        {
            return 3;
        }

        let broker = NetworkBroker::new(context.network.as_ref(), audit);
        let reason = format!(
            "one-time approval token {} prestate {}",
            &token[..8],
            &expected_pre_hash[..12]
        );
        let mut rollback = Vec::<RollbackEntry>::new();
        let mut changed = false;

        for requested in requested_rules {
            if Instant::now() >= deadline {
                Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                return 1;
            }
            let immediate = match context.network.list_port_proxy_rules() {
                Ok(rules) => rules,
                Err(_) => {
                    Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                    return 1;
                }
            };
            let listener_rules: Vec<&PortProxyRule> = immediate
                .iter()
                .filter(|existing| same_listener(existing, requested))
                .collect();
            if listener_rules.len() > 1 {
                Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                return 3;
            }
            let listener = listener_rules.first().copied();

            let operation = match action {
                PortProxyAction::Ensure => {
                    if let Some(existing) = listener {
                        if !same_rule(existing, requested) {
                            Self::rollback(
                                &broker,
                                context.network.as_ref(),
                                &mut rollback,
                                &reason,
                            );
                            return 3;
                        }
                        continue;
                    }
                    let op = broker.apply(MODULE_ID, requested, &reason);
                    if op.success {
                        rollback.push(RollbackEntry::Remove(requested.clone()));
                        changed = true;
                    }
                    op
                }
                PortProxyAction::Remove => {
                    let expected = match preconditions.iter().find(|item| {
                        AdbPortProxyPreState::normalize_address(&item.listen_address)
                            == AdbPortProxyPreState::normalize_address(&requested.listen_address)
                            && item.listen_port == requested.listen_port
                    }) {
                        Some(item) => item,
                        None => {
                            Self::rollback(
                                &broker,
                                context.network.as_ref(),
                                &mut rollback,
                                &reason,
                            );
                            return 3;
                        }
                    };
                    if !expected.exists {
                        if listener.is_some() {
                            Self::rollback(
                                &broker,
                                context.network.as_ref(),
                                &mut rollback,
                                &reason,
                            );
                            return 3;
                        }
                        continue;
                    }
                    let Some(existing) = listener.filter(|l| same_rule(l, requested)) else {
                        Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                        return 3;
                    };
                    let op = broker.remove(MODULE_ID, existing, &reason);
                    if op.success {
                        rollback.push(RollbackEntry::Apply(existing.clone()));
                        changed = true;
                    }
                    op
                }
            };

            if !operation.success {
                Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                return 1;
            }

            let after_item = match context.network.list_port_proxy_rules() {
                Ok(rules) => rules,
                Err(_) => {
                    Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                    return 1;
                }
            };
            let verified = match action {
                PortProxyAction::Ensure => after_item.iter().any(|e| same_rule(e, requested)),
                PortProxyAction::Remove => after_item.iter().all(|e| !same_listener(e, requested)),
            };
            if !verified {
                Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                return 1;
            }
        }

        let final_rules = match context.network.list_port_proxy_rules() {
            Ok(rules) => rules,
            Err(_) => {
                Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
                return 1;
            }
        };
        let final_matches = match action {
            PortProxyAction::Ensure => requested_rules
                .iter()
                .all(|req| final_rules.iter().any(|e| same_rule(e, req))),
            PortProxyAction::Remove => requested_rules
                .iter()
                .all(|req| final_rules.iter().all(|e| !same_listener(e, req))),
        };
        if !final_matches {
            Self::rollback(&broker, context.network.as_ref(), &mut rollback, &reason);
            return 1;
        }

        if changed { 0 } else { 10 }
    }

    fn rollback(
        broker: &NetworkBroker<'_, dyn NetworkBrokerBackend>,
        network: &dyn NetworkBrokerBackend,
        rollback: &mut Vec<RollbackEntry>,
        reason: &str,
    ) {
        let rollback_deadline = Instant::now() + ROLLBACK_DEADLINE;
        while let Some(entry) = rollback.pop() {
            if Instant::now() >= rollback_deadline {
                break;
            }
            let Ok(current) = network.list_port_proxy_rules() else {
                break;
            };
            match entry {
                RollbackEntry::Remove(rule) => {
                    let matches: Vec<&PortProxyRule> =
                        current.iter().filter(|e| same_listener(e, &rule)).collect();
                    if matches.len() == 1 && same_rule(matches[0], &rule) {
                        let _ = broker.remove(MODULE_ID, &rule, &format!("rollback {reason}"));
                    }
                }
                RollbackEntry::Apply(rule) => {
                    let matches: Vec<&PortProxyRule> =
                        current.iter().filter(|e| same_listener(e, &rule)).collect();
                    if matches.is_empty() {
                        let _ = broker.apply(MODULE_ID, &rule, &format!("rollback {reason}"));
                    }
                }
            }
        }
    }
}

/// Staged one-time `portproxy` approval held in memory between first click (consent staging)
/// and second click (elevated execution).
#[derive(Debug, Clone)]
pub struct StagedPortProxyApproval {
    pub token: String,
    pub request_path: PathBuf,
    pub digest_sha256: String,
    pub broker_path: PathBuf,
    pub broker_sha256: String,
    pub pre_state_sha256: String,
    pub expires_at: Timestamp,
}

/// Two-step IPC caller for approved ADB `portproxy` operations.
pub struct AdbPortProxyApprovalClient;

impl AdbPortProxyApprovalClient {
    /// Stages a request JSON bound to the current `portproxy` pre-state and broker SHA-256.
    pub fn stage_request(
        request_root: &Path,
        broker_path: &Path,
        broker_sha256: &str,
        action: &str,
        rules: &[PortProxyRule],
        current_rules: &[PortProxyRule],
        now: Timestamp,
    ) -> Result<StagedPortProxyApproval, String> {
        Self::stage_request_within(
            request_root,
            broker_path,
            broker_sha256,
            action,
            rules,
            current_rules,
            now,
            None,
        )
    }

    /// Stages a request JSON while enforcing reparse-free checks stopping at `reparse_stop_root`
    /// when supplied (useful for temp directories on macOS/Linux).
    #[allow(clippy::too_many_arguments)]
    pub fn stage_request_within(
        request_root: &Path,
        broker_path: &Path,
        broker_sha256: &str,
        action: &str,
        rules: &[PortProxyRule],
        current_rules: &[PortProxyRule],
        now: Timestamp,
        reparse_stop_root: Option<&Path>,
    ) -> Result<StagedPortProxyApproval, String> {
        if !action.eq_ignore_ascii_case("Ensure") && !action.eq_ignore_ascii_case("Remove") {
            return Err("Invalid portproxy action; expected Ensure or Remove.".to_owned());
        }
        if !validate_rules(rules) {
            return Err(
                "Portproxy rules are invalid or exceed bounds (1..=4 unique listeners).".to_owned(),
            );
        }
        if !is_hex(broker_sha256, 64)
            || !broker_path.is_absolute()
            || reject_device_or_ads_path(broker_path).is_err()
        {
            return Err("Broker identity is invalid.".to_owned());
        }
        reject_device_or_ads_path(request_root)?;

        fs::create_dir_all(request_root).map_err(|e| format!("create request dir failed: {e}"))?;
        let root_has_reparse = match reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, request_root),
            None if cfg!(windows) => contains_reparse_point(request_root),
            None => is_reparse_point(request_root),
        };
        if root_has_reparse {
            return Err("Request directory contains a reparse point.".to_owned());
        }
        let preconditions = AdbPortProxyPreState::capture(rules, current_rules)?;
        let pre_state_sha256 = AdbPortProxyPreState::hash(&preconditions);
        let token = random_hex_token(16).map_err(|e| format!("token generation failed: {e}"))?;
        let expires_at = now
            .checked_add_seconds(300)
            .ok_or_else(|| "timestamp overflow".to_owned())?;
        let request_path = normalize_lexical(request_root).join(format!("{token}.json"));

        let payload = json!({
            "schemaVersion": 2,
            "token": token,
            "moduleId": MODULE_ID,
            "createdAt": now.to_rfc3339(),
            "expiresAt": expires_at.to_rfc3339(),
            "action": if action.eq_ignore_ascii_case("Ensure") { "Ensure" } else { "Remove" },
            "rules": rules,
            "preconditions": preconditions,
            "preStateSha256": pre_state_sha256,
            "broker": {
                "path": broker_path.to_string_lossy(),
                "sha256": broker_sha256.to_ascii_lowercase(),
            }
        });
        let content = serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("request serialization failed: {e}"))?;
        if content.len() as u64 > MAX_REQUEST_BYTES {
            return Err("approval request exceeds the 64 KiB safety limit.".to_owned());
        }
        let digest_sha256 = sha256_bytes(content.as_bytes());
        write_new_file_synced(&request_path, content.as_bytes())
            .map_err(|e| format!("failed to write staged approval request: {e}"))?;

        Ok(StagedPortProxyApproval {
            token,
            request_path,
            digest_sha256,
            broker_path: broker_path.to_path_buf(),
            broker_sha256: broker_sha256.to_ascii_lowercase(),
            pre_state_sha256,
            expires_at,
        })
    }

    /// Re-verifies the in-memory digest and broker binary hash before calling `launcher`.
    /// Rejects disk tampering or broker binary replacement before any UAC prompt is shown.
    pub fn verify_before_launch(
        staged: &StagedPortProxyApproval,
        current_broker_sha256: &str,
        now: Timestamp,
    ) -> Result<Vec<String>, String> {
        Self::verify_before_launch_within(staged, current_broker_sha256, now, None)
    }

    /// Same as [`Self::verify_before_launch`], checking ancestor reparse points up to
    /// `reparse_stop_root` when provided.
    pub fn verify_before_launch_within(
        staged: &StagedPortProxyApproval,
        current_broker_sha256: &str,
        now: Timestamp,
        reparse_stop_root: Option<&Path>,
    ) -> Result<Vec<String>, String> {
        if now >= staged.expires_at {
            return Err("Staged portproxy approval has expired.".to_owned());
        }
        if !fixed_hex_eq(&staged.broker_sha256, current_broker_sha256) {
            return Err("Broker binary changed after approval was staged.".to_owned());
        }
        let has_reparse = match reparse_stop_root {
            Some(stop) => contains_reparse_point_within(stop, &staged.request_path),
            None if cfg!(windows) => contains_reparse_point(&staged.request_path),
            None => is_reparse_point(&staged.request_path),
        };
        if has_reparse {
            return Err("Staged approval file became a reparse point.".to_owned());
        }
        let bytes = read_bounded_exclusive(&staged.request_path, MAX_REQUEST_BYTES)
            .map_err(|_| "Staged approval file could not be read safely.".to_owned())?;
        let actual_digest = sha256_bytes(&bytes);
        if !fixed_hex_eq(&actual_digest, &staged.digest_sha256) {
            return Err("Staged approval request changed on disk before elevation.".to_owned());
        }
        Ok(vec![
            "portproxy".to_owned(),
            "execute-request".to_owned(),
            "--request-file".to_owned(),
            staged.request_path.to_string_lossy().into_owned(),
            "--token".to_owned(),
            staged.token.clone(),
            "--digest".to_owned(),
            staged.digest_sha256.clone(),
            "--broker-sha256".to_owned(),
            staged.broker_sha256.clone(),
        ])
    }

    /// Launches the installed elevated broker via UAC (`ShellExecuteExW` `runas`, hidden).
    #[cfg(windows)]
    pub fn execute_staged_elevated(staged: &StagedPortProxyApproval) -> Result<i32, String> {
        let installed = resolve_broker_executable()?;
        is_trusted_broker(&installed)?;
        if !is_gui_pe_executable(&installed)? {
            return Err("Elevated broker binary is not a Windows GUI executable.".to_owned());
        }
        if !paths_equal(&installed, &staged.broker_path) {
            return Err("Installed broker path no longer matches staged approval.".to_owned());
        }
        ensure_no_reparse_point(&staged.request_path)?;
        let current_hash = sha256_file(&installed)
            .map_err(|e| format!("Failed to hash broker executable: {e}"))?;
        let args = Self::verify_before_launch(staged, &current_hash, Timestamp::now_utc())?;
        let workdir = installed.parent();
        let res = crate::win_native::shell_execute_runas_wait(
            &installed,
            &args,
            workdir,
            Duration::from_secs(180),
        );
        try_delete_file(&staged.request_path);
        res
    }

    #[cfg(not(windows))]
    pub fn execute_staged_elevated(_staged: &StagedPortProxyApproval) -> Result<i32, String> {
        let _ = (
            ensure_no_reparse_point,
            is_gui_pe_executable,
            resolve_broker_executable,
        );
        Err("Elevated portproxy approvals require Windows.".to_owned())
    }
}

fn read_bounded_exclusive(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    #[cfg(windows)]
    let mut file = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_SHARE_READ (1): forbid concurrent writers/deleters while tolerating transient AV scans.
        let mut last_err = None;
        let mut opened = None;
        for attempt in 0..10u32 {
            match OpenOptions::new().read(true).share_mode(1).open(path) {
                Ok(f) => {
                    opened = Some(f);
                    break;
                }
                Err(err) if matches!(err.raw_os_error(), Some(32) | Some(5)) && attempt < 9 => {
                    last_err = Some(err);
                    std::thread::sleep(Duration::from_millis(2 + u64::from(attempt)));
                }
                Err(err) => return Err(err),
            }
        }
        match opened {
            Some(f) => f,
            None => return Err(last_err.unwrap()),
        }
    };
    #[cfg(not(windows))]
    let mut file = OpenOptions::new().read(true).open(path)?;

    let len = file.metadata()?.len();
    if len == 0 || len > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request file exceeds bounded size",
        ));
    }
    let mut buf = Vec::with_capacity(len as usize);
    (&mut file).take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.is_empty() || buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "request file exceeds bounded size",
        ));
    }
    Ok(buf)
}

fn validate_broker_identity(
    root: &serde_json::Map<String, Value>,
    actual_broker_path: &Path,
    expected_broker_hash: &str,
) -> bool {
    let Some(broker) = root.get("broker").and_then(Value::as_object) else {
        return false;
    };
    if !has_exact_keys(broker, &["path", "sha256"]) {
        return false;
    }
    let path_str = broker.get("path").and_then(Value::as_str).unwrap_or("");
    let hash = broker.get("sha256").and_then(Value::as_str).unwrap_or("");
    let claimed_path = Path::new(path_str);
    if !claimed_path.is_absolute() || !is_hex(hash, 64) {
        return false;
    }
    if !paths_equal(claimed_path, actual_broker_path) || !fixed_hex_eq(hash, expected_broker_hash) {
        return false;
    }
    match sha256_file(actual_broker_path) {
        Ok(disk_hash) => fixed_hex_eq(&disk_hash, hash),
        Err(_) => false,
    }
}

fn parse_rules(value: Option<&Value>) -> Option<Vec<PortProxyRule>> {
    let arr = value?.as_array()?;
    let mut rules = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        if !has_exact_keys(
            obj,
            &[
                "listenAddress",
                "listenPort",
                "connectAddress",
                "connectPort",
            ],
        ) {
            return None;
        }
        rules.push(PortProxyRule {
            listen_address: obj.get("listenAddress")?.as_str()?.to_owned(),
            listen_port: i32::try_from(obj.get("listenPort")?.as_i64()?).ok()?,
            connect_address: obj.get("connectAddress")?.as_str()?.to_owned(),
            connect_port: i32::try_from(obj.get("connectPort")?.as_i64()?).ok()?,
        });
    }
    Some(rules)
}

fn parse_preconditions(value: Option<&Value>) -> Option<Vec<AdbPortProxyPrecondition>> {
    let arr = value?.as_array()?;
    let mut items = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        if !has_exact_keys(
            obj,
            &[
                "listenAddress",
                "listenPort",
                "exists",
                "connectAddress",
                "connectPort",
            ],
        ) {
            return None;
        }
        items.push(AdbPortProxyPrecondition {
            listen_address: obj.get("listenAddress")?.as_str()?.to_owned(),
            listen_port: i32::try_from(obj.get("listenPort")?.as_i64()?).ok()?,
            exists: obj.get("exists")?.as_bool()?,
            connect_address: obj.get("connectAddress")?.as_str()?.to_owned(),
            connect_port: i32::try_from(obj.get("connectPort")?.as_i64()?).ok()?,
        });
    }
    Some(items)
}

fn validate_rules(rules: &[PortProxyRule]) -> bool {
    if rules.is_empty() || rules.len() > 4 {
        return false;
    }
    let mut seen = HashSet::new();
    for rule in rules {
        if !is_safe_address_token(&rule.listen_address)
            || !is_safe_address_token(&rule.connect_address)
            || !(1..=65535).contains(&rule.listen_port)
            || !(1..=65535).contains(&rule.connect_port)
        {
            return false;
        }
        let key = format!(
            "{}:{}",
            AdbPortProxyPreState::normalize_address(&rule.listen_address),
            rule.listen_port
        );
        if !seen.insert(key) {
            return false;
        }
    }
    true
}

fn same_listener(left: &PortProxyRule, right: &PortProxyRule) -> bool {
    AdbPortProxyPreState::normalize_address(&left.listen_address)
        == AdbPortProxyPreState::normalize_address(&right.listen_address)
        && left.listen_port == right.listen_port
}

fn same_rule(left: &PortProxyRule, right: &PortProxyRule) -> bool {
    same_listener(left, right)
        && AdbPortProxyPreState::normalize_address(&left.connect_address)
            == AdbPortProxyPreState::normalize_address(&right.connect_address)
        && left.connect_port == right.connect_port
}

fn get_option_ci<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let idx = args.iter().position(|a| a.eq_ignore_ascii_case(name))?;
    args.get(idx + 1).map(String::as_str)
}
