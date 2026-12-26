//! `mpt settings schema|get|set <module-id>` over live Runner `HostControl`.

use crate::args::{get_option, has_flag, positional_args, write_line_tolerant};
use crate::ipc_clients::HostControlClient;
use crate::paths::parse_optional_data_root;
use crate::redact::redact;
use crate::time_util::format_proto_timestamp;
use crate::tool::host_endpoint_option;
use mpt_protocol::{host, struct_to_json};
use serde_json::{Value, json};
use std::io::Write;

/// Parses a settings patch from inline `--patch` JSON or `--patch-file <path>`.
/// Strips UTF-8 BOM and requires a JSON object.
pub fn parse_settings_patch(inline: Option<&str>, file_path: Option<&str>) -> Result<Value, String> {
    if inline.is_some() && file_path.is_some() {
        return Err("Use either --patch or --patch-file, not both.".to_owned());
    }
    let raw = if let Some(path) = file_path {
        std::fs::read_to_string(path)
            .map_err(|err| format!("Failed to read --patch-file '{path}': {err}"))?
    } else if let Some(text) = inline {
        text.to_owned()
    } else {
        return Err("settings set requires --patch <json> or --patch-file <path>.".to_owned());
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let parsed: Value = serde_json::from_str(clean)
        .map_err(|err| format!("Invalid settings patch JSON: {}", redact(&err.to_string())))?;
    if !parsed.is_object() {
        return Err("Settings patch must be a JSON object.".to_owned());
    }
    Ok(parsed)
}

/// Parses `--expected-revision <rev>` as a strict `u64`.
pub fn parse_expected_revision(raw: Option<&str>) -> Result<u64, String> {
    let text = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "settings set requires --expected-revision <rev> (read current revision with 'mpt settings get <module-id>')."
                .to_owned()
        })?;
    text.parse::<u64>()
        .map_err(|_| "--expected-revision must be a non-negative integer.".to_owned())
}

/// Formats a `host::SettingsSnapshot` into camelCase JSON matching `proto/mpt_host_control_v1.proto`.
pub fn settings_snapshot_json(snap: &host::SettingsSnapshot) -> Value {
    let values = snap
        .values
        .as_ref()
        .map(struct_to_json)
        .unwrap_or_else(|| json!({}));
    json!({
        "moduleId": snap.module_id,
        "revision": snap.revision,
        "values": values,
        "updatedAt": snap.updated_at.as_ref().map(format_proto_timestamp),
        "applyState": snap.apply_state,
        "applyMessage": snap.apply_message,
    })
}

/// Formats a `host::SettingsSchema` into camelCase JSON (parsing `schema_json` when valid JSON).
pub fn settings_schema_json(schema: &host::SettingsSchema) -> Value {
    let parsed = serde_json::from_str::<Value>(&schema.schema_json)
        .unwrap_or_else(|_| Value::String(schema.schema_json.clone()));
    json!({
        "moduleId": schema.module_id,
        "schema": parsed,
    })
}

/// Handles `mpt settings <schema|get|set> <module-id> [options]`.
pub async fn run_settings<W: Write + ?Sized, E: Write + ?Sized>(
    args: &[String],
    stdout: &mut W,
    stderr: &mut E,
) -> i32 {
    let subcommand = args
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let rest = args.get(1..).unwrap_or(&[]);
    let json_mode = has_flag(args, "--json");
    let endpoint = host_endpoint_option(args);
    let data_root = parse_optional_data_root(get_option(args, "--data-root"));

    if !matches!(subcommand.as_str(), "schema" | "get" | "set") {
        write_line_tolerant(
            stderr,
            "mpt settings <schema|get|set> <module-id> [--expected-revision <rev> --patch <json>|--patch-file <path>] [--json]",
        );
        return 2;
    }

    let Some(module_id) = positional_args(rest).into_iter().next() else {
        write_line_tolerant(stderr, &format!("mpt settings {subcommand} <module-id>"));
        return 2;
    };

    if subcommand == "set" {
        let expected_rev = match parse_expected_revision(get_option(rest, "--expected-revision")) {
            Ok(rev) => rev,
            Err(msg) => {
                write_line_tolerant(stderr, &msg);
                return 2;
            }
        };
        let patch = match parse_settings_patch(
            get_option(rest, "--patch"),
            get_option(rest, "--patch-file"),
        ) {
            Ok(v) => v,
            Err(msg) => {
                write_line_tolerant(stderr, &msg);
                return 2;
            }
        };
        let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
            Ok(c) => c,
            Err(err) => {
                write_line_tolerant(stderr, &redact(&err.to_string()));
                return 1;
            }
        };
        return match client
            .update_settings(module_id, expected_rev, &patch)
            .await
        {
            Ok(snap) => {
                write_line_tolerant(
                    stdout,
                    &serde_json::to_string_pretty(&settings_snapshot_json(&snap))
                        .unwrap_or_default(),
                );
                if !snap.apply_message.is_empty() && snap.apply_state != "applied" {
                    write_line_tolerant(
                        stderr,
                        &format!(
                            "Warning: settings applyState={} ({})",
                            snap.apply_state,
                            redact(&snap.apply_message)
                        ),
                    );
                }
                0
            }
            Err(status) if status.code() == tonic::Code::Aborted => {
                write_line_tolerant(
                    stderr,
                    &format!(
                        "Settings conflict (MPT_SETTINGS_CONFLICT): {}. Run 'mpt settings get {module_id}' and retry with the latest revision.",
                        redact(status.message())
                    ),
                );
                1
            }
            Err(status) => {
                write_line_tolerant(
                    stderr,
                    &format!("Settings update failed: {}", redact(status.message())),
                );
                1
            }
        };
    }

    let mut client = match HostControlClient::connect(endpoint, data_root.as_deref()).await {
        Ok(c) => c,
        Err(err) => {
            write_line_tolerant(stderr, &redact(&err.to_string()));
            return 1;
        }
    };

    if subcommand == "schema" {
        return match client.get_settings_schema(module_id).await {
            Ok(schema) => {
                if json_mode {
                    write_line_tolerant(
                        stdout,
                        &serde_json::to_string_pretty(&settings_schema_json(&schema))
                            .unwrap_or_default(),
                    );
                } else {
                    let parsed = serde_json::from_str::<Value>(&schema.schema_json)
                        .and_then(|v| serde_json::to_string_pretty(&v))
                        .unwrap_or_else(|_| schema.schema_json.clone());
                    write_line_tolerant(stdout, &parsed);
                }
                0
            }
            Err(status) => {
                write_line_tolerant(
                    stderr,
                    &format!("Settings schema request failed: {}", redact(status.message())),
                );
                1
            }
        };
    }

    match client.get_settings(module_id).await {
        Ok(snap) => {
            write_line_tolerant(
                stdout,
                &serde_json::to_string_pretty(&settings_snapshot_json(&snap)).unwrap_or_default(),
            );
            0
        }
        Err(status) => {
            write_line_tolerant(
                stderr,
                &format!("Settings request failed: {}", redact(status.message())),
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpt_protocol::json_to_struct;

    #[test]
    fn parses_patch_and_revision_strictly() {
        assert_eq!(parse_expected_revision(Some("0")).unwrap(), 0);
        assert_eq!(parse_expected_revision(Some(" 42 ")).unwrap(), 42);
        assert!(parse_expected_revision(None).is_err());
        assert!(parse_expected_revision(Some("-1")).is_err());
        assert!(parse_expected_revision(Some("abc")).is_err());

        let patch = parse_settings_patch(Some(r#"{"scale":1.5}"#), None).unwrap();
        assert_eq!(patch["scale"], 1.5);
        assert!(parse_settings_patch(Some("[1,2]"), None).is_err());
        assert!(parse_settings_patch(None, None).is_err());
        assert!(parse_settings_patch(Some("{}"), Some("a.json")).is_err());

        let nanos = crate::time_util::now_utc().1;
        let file = std::env::temp_dir().join(format!(
            "mpt-cli-patch-{}-{nanos}.json",
            std::process::id()
        ));
        std::fs::write(&file, "\u{feff}{\"enabled\":true}").unwrap();
        let from_file = parse_settings_patch(None, Some(&file.to_string_lossy())).unwrap();
        assert_eq!(from_file["enabled"], true);
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn formats_settings_snapshot_and_schema_json() {
        let snap = host::SettingsSnapshot {
            module_id: "screenshot".to_owned(),
            revision: 3,
            values: Some(json_to_struct(&json!({ "scale": 1.5 }))),
            updated_at: Some(prost_types::Timestamp {
                seconds: 1_700_000_000,
                nanos: 0,
            }),
            apply_state: "applied".to_owned(),
            apply_message: String::new(),
        };
        let val = settings_snapshot_json(&snap);
        assert_eq!(val["moduleId"], "screenshot");
        assert_eq!(val["revision"], 3);
        assert_eq!(val["values"]["scale"], 1.5);
        assert_eq!(val["applyState"], "applied");

        let schema = host::SettingsSchema {
            module_id: "screenshot".to_owned(),
            schema_json: r#"{"type":"object","properties":{"scale":{"type":"number"}}}"#.to_owned(),
        };
        let s_val = settings_schema_json(&schema);
        assert_eq!(s_val["schema"]["type"], "object");
        assert_eq!(s_val["schema"]["properties"]["scale"]["type"], "number");
    }
}
