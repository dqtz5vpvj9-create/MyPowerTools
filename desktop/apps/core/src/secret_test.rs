//! Disposable credential vault self-test backing host-only `broker.secret.self-test`.
//!
//! Security boundaries:
//! - Round-trips only a freshly generated UUID v4 probe value under a freshly generated
//!   probe key inside the reserved `diagnostics.secret-self-test` namespace.
//! - Rejects caller-supplied module, name, key, namespace, reference, URI, secret, or
//!   value fields; accepts only an optional single-line `reason` label without echoing it.
//! - Never reads, overwrites, or deletes user keys, and refuses to proceed if the
//!   generated probe key unexpectedly already exists.
//! - Never logs or echoes secret values, labels, or raw backend error payloads.
//! - Runs all credential store I/O inside `tokio::task::spawn_blocking` and cleans up
//!   the disposable probe key on error, mismatch, or unwind.

use std::path::PathBuf;

use anyhow::{Result, anyhow, bail, ensure};
use mpt_transfer::{SecretStore, default_secret_store};
use serde_json::{Value, json};
use uuid::Uuid;

const SELF_TEST_NAMESPACE: &str = "diagnostics.secret-self-test";
const PROBE_KEY_PREFIX: &str = "self-test-";
const PROBE_VALUE_PREFIX: &str = "mpt-secret-self-test-";
const MAX_REASON_CHARS: usize = 512;

/// Executes a disposable round-trip self-test against the platform secret store.
pub(crate) async fn run(root: PathBuf, args: Value) -> Result<Value> {
    validate_args(&args)?;
    ensure!(
        !root.as_os_str().is_empty(),
        "secret self-test data root must not be empty"
    );

    tokio::task::spawn_blocking(move || {
        let store = default_secret_store(&root);
        run_with_store(store.as_ref())
    })
    .await
    .map_err(|_| anyhow!("secret self-test worker task failed"))?
}

fn validate_args(args: &Value) -> Result<()> {
    let map = match args {
        Value::Null => return Ok(()),
        Value::Object(map) => map,
        _ => bail!("secret self-test arguments must be a JSON object"),
    };

    for (key, value) in map {
        if key != "reason" {
            bail!("unexpected secret self-test argument; only optional 'reason' is allowed");
        }
        validate_reason(value)?;
    }

    Ok(())
}

fn validate_reason(value: &Value) -> Result<()> {
    match value {
        Value::Null => Ok(()),
        Value::String(raw) => {
            ensure!(
                !raw.trim().is_empty()
                    && !raw.chars().any(char::is_control)
                    && raw.chars().count() <= MAX_REASON_CHARS,
                "secret self-test reason must be a non-empty single-line label of at most {MAX_REASON_CHARS} characters"
            );
            Ok(())
        }
        _ => bail!("secret self-test reason must be a string"),
    }
}

fn generate_probe() -> (String, String) {
    let key = format!("{PROBE_KEY_PREFIX}{}", Uuid::new_v4().simple());
    let value = format!("{PROBE_VALUE_PREFIX}{}", Uuid::new_v4().simple());
    (key, value)
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

struct ProbeCleanupGuard<'a> {
    store: &'a dyn SecretStore,
    namespace: &'a str,
    key: &'a str,
    active: bool,
}

impl<'a> ProbeCleanupGuard<'a> {
    fn new(store: &'a dyn SecretStore, namespace: &'a str, key: &'a str) -> Self {
        Self {
            store,
            namespace,
            key,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }

    fn cleanup(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        self.store.delete(self.namespace, self.key)
    }
}

impl Drop for ProbeCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.store.delete(self.namespace, self.key);
        }
    }
}

fn run_with_store(store: &dyn SecretStore) -> Result<Value> {
    let (probe_key, probe_value) = generate_probe();

    let existing = store
        .read(SELF_TEST_NAMESPACE, &probe_key)
        .map_err(|_| anyhow!("secret self-test failed during pre-check"))?;
    ensure!(
        existing.is_none(),
        "secret self-test failed: generated probe key already exists"
    );

    let mut guard = ProbeCleanupGuard::new(store, SELF_TEST_NAMESPACE, &probe_key);
    let outcome = (|| -> Result<()> {
        store
            .save(SELF_TEST_NAMESPACE, &probe_key, &probe_value)
            .map_err(|_| anyhow!("secret self-test failed during write"))?;

        let read_back = store
            .read(SELF_TEST_NAMESPACE, &probe_key)
            .map_err(|_| anyhow!("secret self-test failed during read"))?;
        let Some(actual) = read_back else {
            bail!("secret self-test failed: saved probe value was missing on read");
        };
        ensure!(
            constant_time_eq(actual.as_bytes(), probe_value.as_bytes()),
            "secret self-test failed: round-trip value mismatch"
        );

        store
            .delete(SELF_TEST_NAMESPACE, &probe_key)
            .map_err(|_| anyhow!("secret self-test failed during delete"))?;

        let after_delete = store
            .read(SELF_TEST_NAMESPACE, &probe_key)
            .map_err(|_| anyhow!("secret self-test failed during delete verification"))?;
        ensure!(
            after_delete.is_none(),
            "secret self-test failed: probe key remained present after delete"
        );

        guard.disarm();
        Ok(())
    })();

    if let Err(err) = outcome {
        if guard.cleanup().is_err() {
            bail!("{err}; probe cleanup failed");
        }
        return Err(err);
    }

    Ok(json!({
        "ok": true,
        "namespace": SELF_TEST_NAMESPACE,
        "probeKey": probe_key,
        "cleanedUp": true,
        "message": "secret store self-test passed",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FailureMode {
        None,
        FailPreRead,
        CollidePreRead,
        FailSaveWithPartialValue,
        FailReadBack,
        MissingReadBack,
        CorruptReadBack,
        FailDeleteOnce,
        FailDeleteAlways,
        FailPostDeleteRead,
        ResidualAfterDelete,
        PanicOnReadBack,
    }

    struct StoreState {
        entries: HashMap<(String, String), String>,
        ops: Vec<(&'static str, String, String)>,
        saved_values: Vec<String>,
        read_count: usize,
        delete_count: usize,
        mode: FailureMode,
    }

    struct RecordingSecretStore {
        state: Mutex<StoreState>,
    }

    impl RecordingSecretStore {
        fn seeded(entries: &[(&str, &str, &str)], mode: FailureMode) -> Self {
            let map = entries
                .iter()
                .map(|&(m, k, v)| ((m.to_owned(), k.to_owned()), v.to_owned()))
                .collect();
            Self {
                state: Mutex::new(StoreState {
                    entries: map,
                    ops: Vec::new(),
                    saved_values: Vec::new(),
                    read_count: 0,
                    delete_count: 0,
                    mode,
                }),
            }
        }

        fn snapshot(
            &self,
        ) -> (
            HashMap<(String, String), String>,
            Vec<(&'static str, String, String)>,
            Vec<String>,
            usize,
        ) {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.entries.clone(),
                guard.ops.clone(),
                guard.saved_values.clone(),
                guard.delete_count,
            )
        }
    }

    impl SecretStore for RecordingSecretStore {
        fn read(&self, module: &str, key: &str) -> Result<Option<String>> {
            let mut should_panic = false;
            let result = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.ops.push(("read", module.to_owned(), key.to_owned()));
                guard.read_count += 1;
                match (guard.read_count, guard.mode) {
                    (1, FailureMode::FailPreRead) => Err(anyhow!("backend secret=sentinel-pre")),
                    (1, FailureMode::CollidePreRead) => Ok(Some("preexisting-sentinel".to_owned())),
                    (2, FailureMode::FailReadBack) => Err(anyhow!("backend secret=sentinel-read")),
                    (2, FailureMode::MissingReadBack) => Ok(None),
                    (2, FailureMode::CorruptReadBack) => {
                        Ok(Some("wrong-sentinel-value".to_owned()))
                    }
                    (2, FailureMode::PanicOnReadBack) => {
                        should_panic = true;
                        Ok(None)
                    }
                    (3, FailureMode::FailPostDeleteRead) => {
                        Err(anyhow!("backend secret=sentinel-post-delete"))
                    }
                    (3, FailureMode::ResidualAfterDelete) => {
                        Ok(Some("residual-sentinel-value".to_owned()))
                    }
                    _ => Ok(guard
                        .entries
                        .get(&(module.to_owned(), key.to_owned()))
                        .cloned()),
                }
            };
            if should_panic {
                panic!("injected read panic");
            }
            result
        }

        fn save(&self, module: &str, key: &str, value: &str) -> Result<()> {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.ops.push(("save", module.to_owned(), key.to_owned()));
            guard.saved_values.push(value.to_owned());
            if guard.mode == FailureMode::FailSaveWithPartialValue {
                guard
                    .entries
                    .insert((module.to_owned(), key.to_owned()), "partial".to_owned());
                return Err(anyhow!("backend secret=sentinel-write"));
            }
            guard
                .entries
                .insert((module.to_owned(), key.to_owned()), value.to_owned());
            Ok(())
        }

        fn delete(&self, module: &str, key: &str) -> Result<()> {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .ops
                .push(("delete", module.to_owned(), key.to_owned()));
            guard.delete_count += 1;
            match (guard.delete_count, guard.mode) {
                (1, FailureMode::FailDeleteOnce) => {
                    Err(anyhow!("backend secret=sentinel-delete-once"))
                }
                (_, FailureMode::FailDeleteAlways) => {
                    Err(anyhow!("backend secret=sentinel-delete-always"))
                }
                _ => {
                    guard.entries.remove(&(module.to_owned(), key.to_owned()));
                    Ok(())
                }
            }
        }
    }

    fn seeded_map(entries: &[(&str, &str, &str)]) -> HashMap<(String, String), String> {
        entries
            .iter()
            .map(|&(m, k, v)| ((m.to_owned(), k.to_owned()), v.to_owned()))
            .collect()
    }

    fn assert_uuid_v4_simple(value: &str) {
        assert_eq!(value.len(), 32, "expected 32-char simple UUID");
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "expected lowercase hex UUID"
        );
        assert_eq!(value.as_bytes()[12], b'4', "expected UUID v4 version nibble");
        assert!(
            matches!(value.as_bytes()[16], b'8' | b'9' | b'a' | b'b'),
            "expected UUID v4 variant nibble"
        );
    }

    #[test]
    fn secret_self_test_uses_disposable_key() {
        let user_entries = [
            ("file-transfer", "quark-cookie", "user-cookie-value"),
            ("remote-notifications", "device-token", "user-token-value"),
            (SELF_TEST_NAMESPACE, "existing-user-label", "do-not-touch"),
        ];
        let store = RecordingSecretStore::seeded(&user_entries, FailureMode::None);

        let first = run_with_store(&store).expect("self-test succeeds");
        let second = run_with_store(&store).expect("second self-test succeeds");

        assert_eq!(first["ok"], true);
        assert_eq!(first["cleanedUp"], true);
        assert_eq!(first["namespace"], SELF_TEST_NAMESPACE);
        let first_key = first["probeKey"].as_str().expect("probeKey string");
        let second_key = second["probeKey"].as_str().expect("second probeKey string");
        assert_ne!(first_key, second_key);

        let first_suffix = first_key
            .strip_prefix(PROBE_KEY_PREFIX)
            .expect("probe key prefix");
        let second_suffix = second_key
            .strip_prefix(PROBE_KEY_PREFIX)
            .expect("second probe key prefix");
        assert_uuid_v4_simple(first_suffix);
        assert_uuid_v4_simple(second_suffix);

        let (entries, ops, saved_values, delete_count) = store.snapshot();
        assert_eq!(entries, seeded_map(&user_entries));
        assert_eq!(delete_count, 2);
        assert_eq!(saved_values.len(), 2);
        assert_ne!(saved_values[0], saved_values[1]);
        for saved in &saved_values {
            let value_suffix = saved
                .strip_prefix(PROBE_VALUE_PREFIX)
                .expect("probe value prefix");
            assert_uuid_v4_simple(value_suffix);
            assert!(!first.to_string().contains(saved));
            assert!(!second.to_string().contains(saved));
        }

        let expected_ops = vec![
            ("read", SELF_TEST_NAMESPACE.to_owned(), first_key.to_owned()),
            ("save", SELF_TEST_NAMESPACE.to_owned(), first_key.to_owned()),
            ("read", SELF_TEST_NAMESPACE.to_owned(), first_key.to_owned()),
            (
                "delete",
                SELF_TEST_NAMESPACE.to_owned(),
                first_key.to_owned(),
            ),
            ("read", SELF_TEST_NAMESPACE.to_owned(), first_key.to_owned()),
            (
                "read",
                SELF_TEST_NAMESPACE.to_owned(),
                second_key.to_owned(),
            ),
            (
                "save",
                SELF_TEST_NAMESPACE.to_owned(),
                second_key.to_owned(),
            ),
            (
                "read",
                SELF_TEST_NAMESPACE.to_owned(),
                second_key.to_owned(),
            ),
            (
                "delete",
                SELF_TEST_NAMESPACE.to_owned(),
                second_key.to_owned(),
            ),
            (
                "read",
                SELF_TEST_NAMESPACE.to_owned(),
                second_key.to_owned(),
            ),
        ];
        assert_eq!(ops, expected_ops);

        let mem = mpt_transfer::memory_secret_store();
        let mem_result = run_with_store(mem.as_ref()).expect("MemorySecretStore self-test");
        assert_eq!(mem_result["ok"], true);
        assert_eq!(mem_result["cleanedUp"], true);
        assert!(mem.snapshot().is_empty());
    }

    #[test]
    fn secret_self_test_cleans_up_on_errors() {
        let user_entries = [("file-transfer", "user-api-token", "keep-secret")];
        let cases = [
            (
                FailureMode::FailPreRead,
                "pre-check",
                None,
                0usize,
                false,
                true,
            ),
            (
                FailureMode::CollidePreRead,
                "already exists",
                None,
                0usize,
                false,
                true,
            ),
            (
                FailureMode::FailSaveWithPartialValue,
                "during write",
                None,
                1usize,
                true,
                true,
            ),
            (
                FailureMode::FailReadBack,
                "during read",
                None,
                1usize,
                true,
                true,
            ),
            (
                FailureMode::MissingReadBack,
                "missing on read",
                None,
                1usize,
                true,
                true,
            ),
            (
                FailureMode::CorruptReadBack,
                "round-trip value mismatch",
                None,
                1usize,
                true,
                true,
            ),
            (
                FailureMode::FailDeleteOnce,
                "during delete",
                None,
                2usize,
                true,
                true,
            ),
            (
                FailureMode::FailDeleteAlways,
                "during delete",
                Some("probe cleanup failed"),
                2usize,
                true,
                false,
            ),
            (
                FailureMode::FailPostDeleteRead,
                "delete verification",
                None,
                2usize,
                true,
                true,
            ),
            (
                FailureMode::ResidualAfterDelete,
                "remained present after delete",
                None,
                2usize,
                true,
                true,
            ),
        ];

        for (mode, expected_msg, cleanup_msg, expected_deletes, wrote, expect_clean) in cases {
            let store = RecordingSecretStore::seeded(&user_entries, mode);
            let err = run_with_store(&store).expect_err("expected failure");
            let message = err.to_string();
            assert!(
                message.contains(expected_msg),
                "mode {mode:?}: expected {expected_msg:?} in {message:?}"
            );
            match cleanup_msg {
                Some(extra) => assert!(
                    message.contains(extra),
                    "mode {mode:?}: expected {extra:?} in {message:?}"
                ),
                None => assert!(
                    !message.contains("probe cleanup failed"),
                    "mode {mode:?}: unexpected cleanup failure in {message:?}"
                ),
            }
            for forbidden in [
                "sentinel-pre",
                "preexisting-sentinel",
                "sentinel-write",
                "sentinel-read",
                "wrong-sentinel-value",
                "sentinel-delete-once",
                "sentinel-delete-always",
                "sentinel-post-delete",
                "residual-sentinel-value",
                "keep-secret",
            ] {
                assert!(
                    !message.contains(forbidden),
                    "mode {mode:?}: leaked {forbidden:?}"
                );
            }

            let (entries, ops, saved_values, delete_count) = store.snapshot();
            assert_eq!(delete_count, expected_deletes, "mode {mode:?}");
            assert_eq!(saved_values.len(), usize::from(wrote), "mode {mode:?}");
            for saved in &saved_values {
                assert!(
                    !message.contains(saved),
                    "mode {mode:?}: error leaked generated probe value"
                );
            }
            for (_, module, key) in &ops {
                assert_eq!(module, SELF_TEST_NAMESPACE, "mode {mode:?}");
                assert!(key.starts_with(PROBE_KEY_PREFIX), "mode {mode:?}");
                assert_ne!(key, "user-api-token", "mode {mode:?}");
            }
            if expect_clean {
                assert_eq!(entries, seeded_map(&user_entries), "mode {mode:?}");
            } else {
                assert_eq!(
                    entries.get(&("file-transfer".to_owned(), "user-api-token".to_owned())),
                    Some(&"keep-secret".to_owned()),
                    "mode {mode:?}"
                );
            }
        }
    }

    #[test]
    fn secret_self_test_cleans_up_on_panic() {
        let user_entries = [("file-transfer", "user-api-token", "keep-secret")];
        let store = RecordingSecretStore::seeded(&user_entries, FailureMode::PanicOnReadBack);

        let panicked = catch_unwind(AssertUnwindSafe(|| run_with_store(&store)));
        assert!(panicked.is_err());

        let (entries, ops, saved_values, delete_count) = store.snapshot();
        assert_eq!(saved_values.len(), 1);
        assert_eq!(delete_count, 1);
        assert_eq!(entries, seeded_map(&user_entries));
        assert_eq!(ops.len(), 4);
        assert_eq!(ops[3].0, "delete");
        assert_eq!(ops[3].1, SELF_TEST_NAMESPACE);
        assert!(ops[3].2.starts_with(PROBE_KEY_PREFIX));
    }

    #[tokio::test]
    async fn secret_self_test_validates_label_inputs_without_echoing_data() {
        for valid in [
            Value::Null,
            json!({}),
            json!({ "reason": null }),
            json!({ "reason": "CLI broker secret self-test" }),
            json!({ "reason": "诊断自检" }),
        ] {
            assert!(validate_args(&valid).is_ok(), "expected valid args");
        }

        const ERR_ARGS_OBJECT: &str = "secret self-test arguments must be a JSON object";
        const ERR_UNEXPECTED_ARG: &str =
            "unexpected secret self-test argument; only optional 'reason' is allowed";
        const ERR_REASON_TYPE: &str = "secret self-test reason must be a string";
        let err_invalid_reason = format!(
            "secret self-test reason must be a non-empty single-line label of at most {MAX_REASON_CHARS} characters"
        );

        let oversized = "x".repeat(MAX_REASON_CHARS + 1);
        let rejected = [
            (json!([]), "secret-array", ERR_ARGS_OBJECT),
            (
                json!("secret-str-sentinel"),
                "secret-str-sentinel",
                ERR_ARGS_OBJECT,
            ),
            (json!(123), "123", ERR_ARGS_OBJECT),
            (json!(true), "true", ERR_ARGS_OBJECT),
            (
                json!({ "module": "user-module-sentinel" }),
                "user-module-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "reason": "ok-label", "module": "user-module-sentinel" }),
                "ok-label",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "moduleId": "user-modid-sentinel" }),
                "user-modid-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "name": "user-key-sentinel" }),
                "user-key-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "key": "user-key-sentinel" }),
                "user-key-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "namespace": "ns-sentinel" }),
                "ns-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "reference": "secret://file-transfer/cookie" }),
                "cookie",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "uri": "secret://file-transfer/cookie" }),
                "cookie",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "secret": "secret-val-sentinel" }),
                "secret-val-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "value": "val-sentinel" }),
                "val-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "unknown_sentinel": "data-sentinel" }),
                "unknown_sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (
                json!({ "unknown_sentinel": "data-sentinel" }),
                "data-sentinel",
                ERR_UNEXPECTED_ARG,
            ),
            (json!({ "reason": "" }), "", err_invalid_reason.as_str()),
            (
                json!({ "reason": "   " }),
                "   ",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": "line-sentinel\nnext" }),
                "line-sentinel",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": "cr-sentinel\r" }),
                "cr-sentinel",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": "tab-sentinel\t" }),
                "tab-sentinel",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": "nul-sentinel\0" }),
                "nul-sentinel",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": "esc-sentinel\u{001b}[31m" }),
                "esc-sentinel",
                err_invalid_reason.as_str(),
            ),
            (
                json!({ "reason": oversized }),
                "xxxx",
                err_invalid_reason.as_str(),
            ),
            (json!({ "reason": 42 }), "42", ERR_REASON_TYPE),
            (
                json!({ "reason": ["nested-sentinel"] }),
                "nested-sentinel",
                ERR_REASON_TYPE,
            ),
        ];

        for (args, sentinel, expected_error) in rejected {
            let err = run(PathBuf::from("nonexistent-root"), args)
                .await
                .expect_err("expected rejected args");
            let message = err.to_string();
            assert_eq!(message, expected_error);
            if !sentinel.is_empty() {
                assert!(
                    !message.contains(sentinel),
                    "error message echoed rejected input"
                );
            }
        }

        let empty_root = run(PathBuf::new(), json!({}))
            .await
            .expect_err("empty root must be rejected");
        assert!(empty_root.to_string().contains("data root"));
    }

    #[test]
    fn constant_time_eq_checks_exact_bytes() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }
}
