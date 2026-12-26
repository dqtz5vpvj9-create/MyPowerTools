//! Exact command identifiers and argument builders matching
//! `FileTransfer.MyPowerTools` (`tools/file-transfer/src/FileTransfer.MyPowerTools`).

use serde_json::{Map, Value, json};

pub const INSPECT: &str = "file-transfer.inspect";
pub const CONFIGURE: &str = "file-transfer.configure";
pub const PAIRING: &str = "file-transfer.pairing";
pub const PAIR_PREVIEW: &str = "file-transfer.pair.preview";
pub const PAIR_IMPORT: &str = "file-transfer.pair.import";
pub const PEER_CHECK: &str = "file-transfer.peer.check";
pub const PEERS_REMOVE: &str = "file-transfer.peers.remove";
pub const RECEIVE_START: &str = "file-transfer.receive.start";
pub const RECEIVE_STOP: &str = "file-transfer.receive.stop";
pub const SEND_DIRECT: &str = "file-transfer.send.direct";
pub const SEND_CLOUD: &str = "file-transfer.send.cloud";
pub const CLOUD_LIST: &str = "file-transfer.cloud.list";
pub const CLOUD_DOWNLOAD: &str = "file-transfer.cloud.download";
pub const CLOUD_CHECK: &str = "file-transfer.cloud.check";
pub const CLOUD_EXPORT: &str = "file-transfer.cloud.export";
pub const CLOUD_IMPORT: &str = "file-transfer.cloud.import";
pub const CANCEL: &str = "file-transfer.cancel";
pub const OPENLIST_START: &str = "file-transfer.openlist.start";
pub const OPENLIST_CONNECT: &str = "file-transfer.openlist.connect";
pub const OPENLIST_STOP: &str = "file-transfer.openlist.stop";

pub const ASSISTANT_INSPECT: &str = "file-transfer.assistant.inspect";
pub const ASSISTANT_SEND: &str = "file-transfer.assistant.send";
pub const ASSISTANT_SYNC: &str = "file-transfer.assistant.sync";
pub const ASSISTANT_RETRY: &str = "file-transfer.assistant.retry";
pub const ASSISTANT_CANCEL: &str = "file-transfer.assistant.cancel";
pub const ASSISTANT_OPEN: &str = "file-transfer.assistant.open";
pub const ASSISTANT_DEVICES: &str = "file-transfer.assistant.devices";
pub const ASSISTANT_RECEIVE_RESPOND: &str = "file-transfer.assistant.receive.respond";
pub const ASSISTANT_LINK_EXPORT: &str = "file-transfer.assistant.link.export";
pub const ASSISTANT_LINK_PREVIEW: &str = "file-transfer.assistant.link.preview";
pub const ASSISTANT_LINK_IMPORT: &str = "file-transfer.assistant.link.import";
pub const ASSISTANT_STORAGE_INSPECT: &str = "file-transfer.assistant.storage.inspect";
pub const ASSISTANT_STORAGE_CLEAN: &str = "file-transfer.assistant.storage.clean";
pub const ASSISTANT_PUBLIC_JOIN: &str = "file-transfer.assistant.public.join";
pub const ASSISTANT_PUBLIC_LEAVE: &str = "file-transfer.assistant.public.leave";
pub const ASSISTANT_PUBLIC_PRIVATE: &str = "file-transfer.assistant.public.private";
pub const ASSISTANT_PREFERENCES_INSPECT: &str = "file-transfer.assistant.preferences.inspect";
pub const ASSISTANT_PREFERENCES_UPDATE: &str = "file-transfer.assistant.preferences.update";

pub const CLOUD_ACCOUNTS_INSPECT: &str = "file-transfer.cloud.accounts.inspect";
pub const CLOUD_ACCOUNTS_AUTHORIZE_BEGIN: &str = "file-transfer.cloud.accounts.authorize.begin";
pub const CLOUD_ACCOUNTS_AUTHORIZE_STATUS: &str = "file-transfer.cloud.accounts.authorize.status";
pub const CLOUD_ACCOUNTS_AUTHORIZE_CANCEL: &str = "file-transfer.cloud.accounts.authorize.cancel";
pub const CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE: &str = "file-transfer.cloud.accounts.authorize.complete";
pub const CLOUD_ACCOUNTS_DEFAULT: &str = "file-transfer.cloud.accounts.default";
pub const CLOUD_ACCOUNTS_PAUSE: &str = "file-transfer.cloud.accounts.pause";
pub const CLOUD_ACCOUNTS_DISCONNECT: &str = "file-transfer.cloud.accounts.disconnect";
pub const CLOUD_ACCOUNTS_FOLDERS: &str = "file-transfer.cloud.accounts.folders";
pub const CLOUD_ACCOUNTS_DIRECTORY: &str = "file-transfer.cloud.accounts.directory";
pub const CLOUD_ACCOUNTS_PREFERENCES: &str = "file-transfer.cloud.accounts.preferences";

pub const DROP_CREATE: &str = "file-transfer.drop.create";
pub const DROP_LIST: &str = "file-transfer.drop.list";
pub const DROP_REVOKE: &str = "file-transfer.drop.revoke";

/// Exact set of all 52 `file-transfer.*` command identifiers supported by `mpt-transfer`.
pub const ALL_COMMANDS: &[&str] = &[
    INSPECT,
    CONFIGURE,
    PAIRING,
    PAIR_PREVIEW,
    PAIR_IMPORT,
    PEERS_REMOVE,
    PEER_CHECK,
    RECEIVE_START,
    RECEIVE_STOP,
    SEND_DIRECT,
    SEND_CLOUD,
    CLOUD_LIST,
    CLOUD_DOWNLOAD,
    CLOUD_CHECK,
    CLOUD_EXPORT,
    CLOUD_IMPORT,
    CANCEL,
    OPENLIST_START,
    OPENLIST_CONNECT,
    OPENLIST_STOP,
    ASSISTANT_PUBLIC_JOIN,
    ASSISTANT_PUBLIC_LEAVE,
    ASSISTANT_PUBLIC_PRIVATE,
    ASSISTANT_STORAGE_INSPECT,
    ASSISTANT_STORAGE_CLEAN,
    ASSISTANT_INSPECT,
    ASSISTANT_SEND,
    ASSISTANT_SYNC,
    ASSISTANT_RETRY,
    ASSISTANT_CANCEL,
    ASSISTANT_OPEN,
    ASSISTANT_DEVICES,
    ASSISTANT_RECEIVE_RESPOND,
    ASSISTANT_LINK_EXPORT,
    ASSISTANT_LINK_PREVIEW,
    ASSISTANT_LINK_IMPORT,
    ASSISTANT_PREFERENCES_INSPECT,
    ASSISTANT_PREFERENCES_UPDATE,
    CLOUD_ACCOUNTS_INSPECT,
    CLOUD_ACCOUNTS_AUTHORIZE_BEGIN,
    CLOUD_ACCOUNTS_AUTHORIZE_STATUS,
    CLOUD_ACCOUNTS_AUTHORIZE_CANCEL,
    CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE,
    CLOUD_ACCOUNTS_DEFAULT,
    CLOUD_ACCOUNTS_PAUSE,
    CLOUD_ACCOUNTS_DISCONNECT,
    CLOUD_ACCOUNTS_FOLDERS,
    CLOUD_ACCOUNTS_DIRECTORY,
    CLOUD_ACCOUNTS_PREFERENCES,
    DROP_CREATE,
    DROP_LIST,
    DROP_REVOKE,
];

/// Returns `true` if `command` matches one of the 52 real `file-transfer.*` commands.
pub fn is_known_command(command: &str) -> bool {
    ALL_COMMANDS.contains(&command)
}

pub const SHARED_CONVERSATION_FALLBACK: &str = "shared";
pub const DEVICE_KEY_PREFIX: &str = "device:";

/// Commands whose inputs or backend errors may carry credentials or pairing secrets.
pub fn is_secret_command(command: &str) -> bool {
    matches!(
        command,
        PAIRING
            | PAIR_IMPORT
            | ASSISTANT_LINK_EXPORT
            | ASSISTANT_LINK_IMPORT
            | CLOUD_EXPORT
            | CLOUD_IMPORT
            | CLOUD_ACCOUNTS_AUTHORIZE_COMPLETE
            | OPENLIST_START
    )
}

/// Pure read-only inspection commands safe to issue without mutating backend state.
pub fn is_read_only_command(command: &str) -> bool {
    matches!(
        command,
        INSPECT
            | ASSISTANT_INSPECT
            | ASSISTANT_DEVICES
            | ASSISTANT_PREFERENCES_INSPECT
            | ASSISTANT_STORAGE_INSPECT
            | CLOUD_ACCOUNTS_INSPECT
            | CLOUD_ACCOUNTS_AUTHORIZE_STATUS
            | CLOUD_ACCOUNTS_FOLDERS
            | CLOUD_LIST
            | DROP_LIST
    )
}

/// Normalizes a command identifier for dispatch matching.
pub fn normalize_command(raw: &str) -> &str {
    raw.trim()
}

/// Builds a command emission tuple `(command_id, args)`.
pub fn cmd(command: &str, args: Value) -> (String, Value) {
    (command.to_owned(), args)
}

/// Builds arguments for `file-transfer.assistant.send`.
pub fn assistant_send_args(
    text: Option<&str>,
    paths: &[String],
    target_device_id: Option<&str>,
    conversation_key: Option<&str>,
) -> Value {
    let mut map = Map::new();
    if let Some(t) = text.map(str::trim).filter(|t| !t.is_empty()) {
        map.insert("text".to_owned(), Value::String(t.to_owned()));
    }
    if !paths.is_empty() {
        map.insert(
            "paths".to_owned(),
            Value::Array(paths.iter().map(|p| Value::String(p.clone())).collect()),
        );
    }
    if let Some(target) = target_device_id.filter(|s| !s.is_empty()) {
        map.insert("targetDeviceId".to_owned(), Value::String(target.to_owned()));
    } else if let Some(key) = conversation_key.filter(|s| !s.is_empty() && *s != SHARED_CONVERSATION_FALLBACK) {
        map.insert("conversationKey".to_owned(), Value::String(key.to_owned()));
    }
    Value::Object(map)
}

/// Builds arguments for `file-transfer.assistant.preferences.update`.
pub fn preferences_update_args(
    conversation_key: &str,
    draft_text: &str,
    attachment_paths: &[String],
    target_device_id: Option<&str>,
) -> Value {
    let mut map = Map::new();
    if !conversation_key.is_empty() && conversation_key != SHARED_CONVERSATION_FALLBACK {
        map.insert(
            "conversationKey".to_owned(),
            Value::String(conversation_key.to_owned()),
        );
    }
    map.insert("draftText".to_owned(), Value::String(draft_text.to_owned()));
    map.insert(
        "attachmentPaths".to_owned(),
        Value::Array(
            attachment_paths
                .iter()
                .map(|p| Value::String(p.clone()))
                .collect(),
        ),
    );
    map.insert(
        "targetDeviceId".to_owned(),
        match target_device_id.filter(|s| !s.is_empty()) {
            Some(id) => Value::String(id.to_owned()),
            None => Value::Null,
        },
    );
    Value::Object(map)
}

/// Builds arguments for `file-transfer.assistant.receive.respond`.
pub fn receive_respond_args(request_id: &str, accept: bool, remember: bool) -> Value {
    json!({
        "requestId": request_id,
        "accept": accept,
        "remember": accept && remember,
    })
}

/// Builds arguments for `file-transfer.drop.create`.
pub fn drop_create_args(path: &str, ttl_seconds: i64, max_downloads: i64) -> Value {
    json!({
        "path": path.trim(),
        "ttlSeconds": ttl_seconds,
        "maxDownloads": max_downloads,
    })
}

/// Builds arguments for `file-transfer.send.direct` or `file-transfer.send.cloud`.
pub fn legacy_send_args(paths: &[String], peer_id: &str, batch_id: &str) -> Value {
    json!({
        "paths": paths,
        "peerId": peer_id,
        "batchId": batch_id,
    })
}

/// Builds arguments for native web cloud authorization (`file-transfer.cloud.accounts.authorize.begin`).
///
/// Emits strictly `{ providerId, accountId? }`; the desktop parent handles opening external
/// `mpt-web`, secret exchange, and calling `authorize.complete` by `operationId`.
pub fn cloud_authorize_begin_args(provider_id: &str, account_id: Option<&str>) -> Value {
    let mut map = Map::new();
    map.insert(
        "providerId".to_owned(),
        Value::String(provider_id.trim().to_owned()),
    );
    if let Some(id) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
        map.insert("accountId".to_owned(), Value::String(id.to_owned()));
    }
    Value::Object(map)
}

/// Returns a user-visible error message preserving real network/pairing/auth diagnostics
/// while redacting only embedded secret/token values.
pub fn sanitize_error(_command: &str, raw_error: &str) -> String {
    let trimmed = raw_error.trim();
    if trimmed.is_empty() {
        return "操作未完成，请重试。".to_owned();
    }
    let cleaned = redact_inline_secrets(trimmed);
    let mut out = cleaned.chars().take(480).collect::<String>();
    if cleaned.chars().count() > 480 {
        out.push('…');
    }
    out
}

fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    hb.len() >= nb.len() && hb[..nb.len()].eq_ignore_ascii_case(nb)
}

fn is_secret_delim(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '&' | ';' | ',' | '"' | '\'' | ')' | ']' | '}')
}

fn redact_inline_secrets(input: &str) -> String {
    const PREFIXES: &[(&str, &str)] = &[
        ("mpt://pair/", "mpt://pair/[redacted]"),
        ("mpt://assistant/", "mpt://assistant/[redacted]"),
        ("mpt://cloud/", "mpt://cloud/[redacted]"),
        ("authorization: bearer ", "Authorization: Bearer [redacted]"),
        ("bearer ", "Bearer [redacted]"),
        ("refresh_token=", "refresh_token=[redacted]"),
        ("refreshtoken=", "refreshToken=[redacted]"),
        ("password=", "password=[redacted]"),
        ("cookie=", "cookie=[redacted]"),
        ("depositkey=", "depositKey=[redacted]"),
        ("ownerkey=", "ownerKey=[redacted]"),
        ("token=", "token=[redacted]"),
    ];

    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    while idx < input.len() {
        let rest = &input[idx..];
        let mut matched = false;
        for &(pat, replacement) in PREFIXES {
            if starts_with_ascii_ci(rest, pat) {
                out.push_str(replacement);
                let after = idx + pat.len();
                let tail = &input[after..];
                let skip = tail
                    .char_indices()
                    .find(|&(_, ch)| is_secret_delim(ch))
                    .map(|(off, _)| off)
                    .unwrap_or(tail.len());
                idx = after + skip;
                matched = true;
                break;
            }
        }
        if !matched {
            let ch = rest.chars().next().unwrap();
            out.push(ch);
            idx += ch.len_utf8();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_args_distinguish_private_and_shared_targets() {
        let private = assistant_send_args(
            Some("  你好  "),
            &["C:/a.txt".to_owned()],
            Some("phone-1"),
            Some("shared:abc"),
        );
        assert_eq!(private["text"], "你好");
        assert_eq!(private["targetDeviceId"], "phone-1");
        assert!(private.get("conversationKey").is_none());

        let shared = assistant_send_args(Some("hi"), &[], None, Some("shared:abc"));
        assert_eq!(shared["conversationKey"], "shared:abc");
        assert!(shared.get("targetDeviceId").is_none());
    }

    #[test]
    fn sanitize_error_redacts_secrets_while_preserving_diagnostics() {
        let msg = sanitize_error(PAIR_IMPORT, "连接码无效：mpt://pair/secret-xyz");
        assert!(msg.contains("连接码无效"));
        assert!(!msg.contains("secret-xyz"));
        assert!(msg.contains("mpt://pair/[redacted]"));

        let url_msg = sanitize_error(
            ASSISTANT_SYNC,
            "failed connecting to https://example.com/dav: connection refused",
        );
        assert!(url_msg.contains("https://example.com/dav"));
        assert!(url_msg.contains("connection refused"));

        let ok_msg = sanitize_error(ASSISTANT_CANCEL, "条目已送达，无法取消。");
        assert_eq!(ok_msg, "条目已送达，无法取消。");
    }

    #[test]
    fn receive_respond_never_remembers_on_reject() {
        let rejected = receive_respond_args("req-1", false, true);
        assert_eq!(rejected["accept"], false);
        assert_eq!(rejected["remember"], false);
    }

    #[test]
    fn cloud_authorize_begin_args_omits_native_flag_and_secrets() {
        let fresh = cloud_authorize_begin_args("quark", None);
        assert_eq!(fresh, json!({ "providerId": "quark" }));
        assert!(fresh.get("nativeAuthorizationAvailable").is_none());
        assert!(fresh.get("accountId").is_none());

        let reauth = cloud_authorize_begin_args("baidu", Some("acc-1"));
        assert_eq!(reauth, json!({ "providerId": "baidu", "accountId": "acc-1" }));
        assert!(reauth.get("nativeAuthorizationAvailable").is_none());
    }

    #[test]
    fn sanitize_error_catches_case_insensitive_secret_markers() {
        for (raw, secret) in [
            ("Refresh_Token=xyz failed", "xyz"),
            ("Authorization: Bearer secret-123 rejected", "secret-123"),
            ("bad mpt://assistant/opaque code", "opaque"),
            ("ownerKey=deadbeef mismatch", "deadbeef"),
        ] {
            let sanitized = sanitize_error(CLOUD_ACCOUNTS_INSPECT, raw);
            assert!(!sanitized.contains(secret), "leaked secret in {sanitized}");
            assert!(sanitized.contains("[redacted]"), "expected redaction in {sanitized}");
        }
    }

    #[test]
    fn all_commands_contains_52_unique_ids() {
        let set: std::collections::BTreeSet<&str> = ALL_COMMANDS.iter().copied().collect();
        assert_eq!(ALL_COMMANDS.len(), 52);
        assert_eq!(set.len(), 52);
        assert!(is_known_command(CLOUD_ACCOUNTS_AUTHORIZE_BEGIN));
        assert!(!is_known_command("file-transfer.unknown"));
    }
}
