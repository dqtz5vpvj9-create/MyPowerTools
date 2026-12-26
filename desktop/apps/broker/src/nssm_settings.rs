//! Pure NSSM 2.24.101 `settings.cpp` / `registry.cpp` / `env.cpp` / `nssm.cpp`
//! edge-behavior helpers (`dump`, `set`, double-NUL blocks, environment & dependency
//! `:`/`+`/`-` protocols, base-0 numbers, affinity canonicalization, and cmd quoting).
//!
//! All functions in this module are pure and side-effect-free so they can be verified
//! deterministically on every platform without touching HKLM or SCM.

use crate::nssm::{NssmExitAction, find_nssm_setting, parse_exit_action};

pub const ADDITIONAL_GETTING: u8 = 1;
pub const ADDITIONAL_SETTING: u8 = 2;
pub const ADDITIONAL_RESETTING: u8 = 4;
pub const ADDITIONAL_CRLF: u8 = 8;
pub const ADDITIONAL_MANDATORY: u8 =
    ADDITIONAL_GETTING | ADDITIONAL_SETTING | ADDITIONAL_RESETTING;

/// All 8 valid NSSM hook pairs in exact upstream `setting_dump_hooks` iteration order.
pub const HOOK_EVENTS_ORDER: &[&str] = &["Start", "Stop", "Exit", "Power", "Rotate"];
pub const HOOK_ACTIONS_ORDER: &[&str] = &["Pre", "Post", "Change", "Resume"];

/// Matches upstream `is_default`: `""`, `"Default"`, or `"*"` (case-insensitive).
pub fn is_default_value(value: &str) -> bool {
    value.is_empty() || value.eq_ignore_ascii_case("Default") || value == "*"
}

/// Returns the default DWORD value for a numeric NSSM parameter, if any.
pub fn default_dword_for(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "appnoconsole"
        | "apprestartdelay"
        | "appstdoutcopyandtruncate"
        | "appstderrcopyandtruncate"
        | "appstopmethodskip"
        | "appredirecthook"
        | "approtatefiles"
        | "approtateonline"
        | "approtateseconds"
        | "approtatebytes"
        | "approtatebyteshigh"
        | "approtatedelay"
        | "apptimestamplog" => Some(0),
        "appkillprocesstree" => Some(1),
        "appstdinsharemode" => Some(2),
        "appstdincreationdisposition"
        | "appstdoutsharemode"
        | "appstderrsharemode" => Some(3),
        "appstdoutcreationdisposition" | "appstderrcreationdisposition" => Some(4),
        "appstdinflagsandattributes"
        | "appstdoutflagsandattributes"
        | "appstderrflagsandattributes" => Some(128),
        "appthrottle"
        | "appstopmethodconsole"
        | "appstopmethodwindow"
        | "appstopmethodthreads" => Some(1500),
        _ => None,
    }
}

/// Returns `Some("")` for string parameters whose upstream default is a non-null empty
/// string (resetting writes `REG_EXPAND_SZ ""` and returns `1`), or `None` when resetting
/// deletes the registry value and returns `0`.
pub fn default_string_for(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "application" | "appparameters" | "appdirectory" | "description" => Some(""),
        "appexit" => Some("Restart"),
        "apppriority" => Some("NORMAL_PRIORITY_CLASS"),
        "objectname" => Some("LocalSystem"),
        _ => None,
    }
}

/// Parses an unsigned 32-bit integer matching upstream `NssmCore.str_number` (`_tcstoul` base 0):
/// accepts leading whitespace, optional `+`/`-` (two's-complement wrap), `0x`/`0X` hex,
/// leading `0` octal, and decimal. Rejects empty strings and trailing bogus characters.
pub fn parse_nssm_number(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && (bytes[i] as char).is_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let mut negative = false;
    if bytes[i] == b'+' || bytes[i] == b'-' {
        negative = bytes[i] == b'-';
        i += 1;
    }
    let mut base: u64 = 10;
    if i < bytes.len() && bytes[i] == b'0' {
        base = 8;
        if i + 1 < bytes.len() && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X') {
            base = 16;
            i += 2;
        }
    }
    let mut digits = 0usize;
    let mut acc: u64 = 0;
    while i < bytes.len() {
        let d = match bytes[i] {
            b'0'..=b'9' => u64::from(bytes[i] - b'0'),
            b'a'..=b'z' => u64::from(bytes[i] - b'a') + 10,
            b'A'..=b'Z' => u64::from(bytes[i] - b'A') + 10,
            _ => break,
        };
        if d >= base {
            break;
        }
        acc = acc.wrapping_mul(base).wrapping_add(d);
        digits += 1;
        i += 1;
    }
    if digits == 0 {
        return None;
    }
    if i != bytes.len() {
        return None;
    }
    let converted = acc as u32;
    Some(if negative {
        0u32.wrapping_sub(converted)
    } else {
        converted
    })
}

fn needs_cmd_escape(ch: char) -> bool {
    matches!(ch, '"' | '&' | '%' | '^' | '<' | '>' | '|')
}

fn needs_cmd_quote(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\x0b' | '"' | '*') || needs_cmd_escape(ch)
}

/// Exact port of `NssmCore.quote` used by `nssm dump` (distinct from `quote_windows_argument`).
///
/// - Empty string becomes `""`.
/// - Strings without quoting/escape chars are emitted verbatim.
/// - Strings containing cmd metacharacters (`"`, `&`, `%`, `^`, `<`, `>`, `|`) are wrapped in
///   `^"..."^` with backslashes doubled before quotes/end and metacharacters caret-escaped.
pub fn nssm_core_quote(unquoted: &str) -> String {
    if unquoted.is_empty() {
        return "\"\"".to_owned();
    }
    let mut escape = false;
    let mut quotes = false;
    for ch in unquoted.chars() {
        if needs_cmd_escape(ch) {
            escape = true;
            quotes = true;
            break;
        }
        if needs_cmd_quote(ch) {
            quotes = true;
        }
    }
    if !quotes {
        return unquoted.to_owned();
    }

    let chars: Vec<char> = unquoted.chars().collect();
    let mut out = String::with_capacity(unquoted.len() + 8);
    if escape {
        out.push('^');
    }
    out.push('"');

    let mut i = 0usize;
    loop {
        let mut slashes = 0usize;
        while i < chars.len() && chars[i] == '\\' {
            i += 1;
            slashes += 1;
        }
        if i == chars.len() {
            append_slashes(&mut out, slashes * 2, escape);
            break;
        }
        if chars[i] == '"' {
            append_slashes(&mut out, slashes * 2 + 1, escape);
            if escape && needs_cmd_escape(chars[i]) {
                out.push('^');
            }
            out.push('"');
        } else {
            append_slashes(&mut out, slashes, escape);
            if escape && needs_cmd_escape(chars[i]) {
                out.push('^');
            }
            out.push(chars[i]);
        }
        i += 1;
    }

    if escape {
        out.push('^');
    }
    out.push('"');
    out
}

fn append_slashes(out: &mut String, count: usize, escape: bool) {
    for _ in 0..count {
        if escape {
            out.push('^');
        }
        out.push('\\');
    }
}

/// Converts a slice of entries into a double-NUL-terminated string (`a\0b\0\0`, or `\0\0` when empty).
pub fn double_null_from_entries(entries: &[String]) -> String {
    if entries.is_empty() {
        return "\0\0".to_owned();
    }
    let mut out = String::new();
    for item in entries {
        out.push_str(item);
        out.push('\0');
    }
    out.push('\0');
    out
}

/// Extracts non-empty entries up to the first double-NUL terminator.
pub fn entries_from_double_null(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < block.len() {
        let rest = &block[offset..];
        if rest.starts_with('\0') {
            break;
        }
        let end = rest.find('\0').unwrap_or(rest.len());
        out.push(rest[..end].to_owned());
        offset += end + 1;
    }
    out
}

/// Converts a double-NUL block into CRLF-separated text (matching `NssmDoubleNull.format_double_null`).
pub fn format_double_null(block: &str) -> String {
    entries_from_double_null(block).join("\r\n")
}

/// Converts CRLF/LF-separated text into non-empty entries, stripping embedded `\r` and stopping at `\0`.
pub fn unformat_double_null_entries(formatted: &str) -> Vec<String> {
    let truncated = formatted
        .split_once('\0')
        .map_or(formatted, |(head, _)| head);
    if truncated.is_empty() {
        return Vec::new();
    }
    truncated
        .replace("\r\n", "\n")
        .split('\n')
        .filter(|row| !row.is_empty())
        .map(|row| row.replace('\r', ""))
        .filter(|row| !row.is_empty())
        .collect()
}

/// Replaces entries matching `append[..key_len]` or appends `append` at the end.
pub fn append_to_double_null_entries(
    existing: &[String],
    append: &str,
    key_len: usize,
    case_sensitive: bool,
) -> Vec<String> {
    if append.is_empty() {
        return existing.to_vec();
    }
    let eff_len = if key_len == 0 || key_len > append.len() {
        append.len()
    } else {
        key_len
    };
    let key = &append[..eff_len];
    let mut out = existing.to_vec();
    let mut replaced = false;
    for entry in &mut out {
        if starts_with_cmp(entry, key, case_sensitive) {
            *entry = append.to_owned();
            replaced = true;
        }
    }
    if !replaced {
        out.push(append.to_owned());
    }
    out
}

/// Removes entries whose prefix matches `remove[..key_len]`.
pub fn remove_from_double_null_entries(
    existing: &[String],
    remove: &str,
    key_len: usize,
    case_sensitive: bool,
) -> Vec<String> {
    if remove.is_empty() {
        return existing.to_vec();
    }
    let eff_len = if key_len == 0 || key_len > remove.len() {
        remove.len()
    } else {
        key_len
    };
    let key = &remove[..eff_len];
    existing
        .iter()
        .filter(|entry| !starts_with_cmp(entry, key, case_sensitive))
        .cloned()
        .collect()
}

fn starts_with_cmp(haystack: &str, prefix: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        haystack.starts_with(prefix)
    } else {
        haystack.len() >= prefix.len()
            && haystack.is_char_boundary(prefix.len())
            && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
    }
}

/// Validates NSSM environment entries (`KEY=VALUE`, allowing leading `=` drive pseudo-vars).
pub fn validate_env_entries(entries: &[String]) -> bool {
    entries.iter().all(|entry| {
        if entry.contains('\0') {
            return false;
        }
        match entry.find('=') {
            Some(pos) => pos > 0 || entry.starts_with('='),
            None => false,
        }
    })
}

/// Applies NSSM's `:`, `+`, `-` environment mutation protocol against `existing`.
/// Returns `Ok(None)` when the setting should be cleared (deleted, exit `0`), or
/// `Ok(Some(entries))` when the updated `REG_MULTI_SZ` list should be written (exit `1`).
pub fn apply_env_protocol(
    existing: &[String],
    raw_value: Option<&str>,
) -> Result<Option<Vec<String>>, String> {
    let Some(raw) = raw_value else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }

    let (op, body) = if let Some(rest) = raw.strip_prefix('+') {
        (1i8, rest)
    } else if let Some(rest) = raw.strip_prefix('-') {
        (-1i8, rest)
    } else if let Some(rest) = raw.strip_prefix(':') {
        (0i8, rest)
    } else {
        (0i8, raw)
    };

    let updated = match op {
        1 => {
            let mut cur = existing.to_vec();
            let additions = unformat_double_null_entries(body);
            for item in additions {
                if item.is_empty() {
                    continue;
                }
                let key_len = item.find('=').map_or(item.len(), |pos| pos + 1);
                cur = append_to_double_null_entries(&cur, &item, key_len, false);
            }
            cur
        }
        -1 => {
            if existing.is_empty() {
                return Ok(None);
            }
            if body.is_empty() || body.starts_with('=') {
                return Err("Environment removal key is invalid.".to_owned());
            }
            let mut cur = existing.to_vec();
            for item in unformat_double_null_entries(body) {
                if item.is_empty() || item.starts_with('=') {
                    return Err("Environment removal key is invalid.".to_owned());
                }
                let key = if item.contains('=') {
                    item
                } else {
                    format!("{item}=")
                };
                cur = remove_from_double_null_entries(&cur, &key, key.len(), false);
            }
            cur
        }
        _ => unformat_double_null_entries(body),
    };

    if updated.is_empty() {
        return Ok(None);
    }
    if !validate_env_entries(&updated) {
        return Err("Environment entries must use KEY=VALUE format.".to_owned());
    }
    Ok(Some(updated))
}

/// Applies NSSM's `:`, `+`, `-` protocol for `DependOnService` (`is_group = false`) or
/// `DependOnGroup` (`is_group = true`). Group names are always stored with a single `+` prefix.
pub fn apply_dependency_protocol(
    existing_same_kind: &[String],
    raw_value: Option<&str>,
    is_group: bool,
) -> Result<Vec<String>, String> {
    let Some(raw) = raw_value else {
        return Ok(Vec::new());
    };
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let normalize_item = |s: &str| -> String {
        if is_group {
            format!("+{}", s.trim_start_matches('+'))
        } else {
            s.to_owned()
        }
    };

    let (op, body) = if let Some(rest) = raw.strip_prefix('+') {
        (1i8, rest)
    } else if let Some(rest) = raw.strip_prefix('-') {
        (-1i8, rest)
    } else if let Some(rest) = raw.strip_prefix(':') {
        (0i8, rest)
    } else {
        (0i8, raw)
    };

    match op {
        1 => {
            let mut cur = existing_same_kind.to_vec();
            for item in unformat_double_null_entries(body) {
                let candidate = normalize_item(&item);
                cur = append_to_double_null_entries(&cur, &candidate, 0, false);
            }
            Ok(cur)
        }
        -1 => {
            if existing_same_kind.is_empty() {
                return Ok(Vec::new());
            }
            let mut cur = existing_same_kind.to_vec();
            for item in unformat_double_null_entries(body) {
                let candidate = normalize_item(&item);
                cur = remove_from_double_null_entries(&cur, &candidate, 0, false);
            }
            Ok(cur)
        }
        _ => Ok(unformat_double_null_entries(body)
            .into_iter()
            .map(|item| normalize_item(&item))
            .collect()),
    }
}

/// Validates and normalizes an `AppExit` subparameter: returns `Ok(None)` for `Default`/`*`/`""`,
/// or `Ok(Some(code_str))` for a valid unsigned exit code.
pub fn validate_exit_subparameter(subparameter: Option<&str>) -> Result<Option<String>, String> {
    match subparameter {
        None => Ok(None),
        Some(s) if is_default_value(s) => Ok(None),
        Some(s) if parse_nssm_number(s).is_some() => Ok(Some(s.trim().to_owned())),
        Some(s) => Err(format!("Invalid exit code '{s}'.")),
    }
}

/// Canonicalizes an NSSM exit action string (`Restart`, `Ignore`, `Exit`, `Suicide`).
pub fn canonical_exit_action(value: &str) -> Option<&'static str> {
    match parse_exit_action(value)? {
        NssmExitAction::Restart => Some("Restart"),
        NssmExitAction::Ignore => Some("Ignore"),
        NssmExitAction::Exit => Some("Exit"),
        NssmExitAction::Suicide => Some("Suicide"),
    }
}

/// Splits and validates an NSSM hook specification (`Event/Action`, truncating each half to 31 chars
/// to match `HookNameLength - 1` in `NssmSettingsTranslation.split_hook_name`).
pub fn split_hook_name(hook_name: &str) -> Option<(String, String)> {
    let (ev, act) = hook_name.split_once('/')?;
    let event: String = ev.trim().chars().take(31).collect();
    let action: String = act.trim().chars().take(31).collect();
    if crate::nssm::is_valid_hook_name(&event, &action) {
        Some((event, action))
    } else {
        None
    }
}

/// Parses an NSSM CPU affinity spec (`All`, `Default`, `*`, `""`, or `n`/`a-b` in `0..=63`)
/// into a 64-bit bitmask (`0` means all/default CPUs).
pub fn affinity_string_to_mask(value: &str) -> Result<u64, String> {
    let trimmed = value.trim();
    if is_default_value(trimmed) || trimmed.eq_ignore_ascii_case("All") {
        return Ok(0);
    }
    let mut mask = 0u64;
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("Invalid affinity '{value}'."));
        }
        if let Some((a, b)) = part.split_once('-') {
            if a.is_empty() || b.is_empty() {
                return Err(format!("Invalid affinity '{value}'."));
            }
            let first = a
                .parse::<u32>()
                .map_err(|_| format!("Invalid affinity '{value}'."))?;
            let last = b
                .parse::<u32>()
                .map_err(|_| format!("Invalid affinity '{value}'."))?;
            if first > 63 || last > 63 || last < first {
                return Err(format!("Invalid affinity '{value}'."));
            }
            for cpu in first..=last {
                mask |= 1u64 << cpu;
            }
        } else {
            let cpu = part
                .parse::<u32>()
                .map_err(|_| format!("Invalid affinity '{value}'."))?;
            if cpu > 63 {
                return Err(format!("Invalid affinity '{value}'."));
            }
            mask |= 1u64 << cpu;
        }
    }
    Ok(mask)
}

/// Formats a 64-bit CPU affinity mask into NSSM's canonical range string
/// (`0,1` for adjacent pairs, `0-2,4` for runs of 3+).
pub fn affinity_mask_to_string(mask: u64) -> Option<String> {
    if mask == 0 {
        return None;
    }
    let mut ranges = Vec::new();
    let mut cpu = 0u32;
    while cpu < 64 {
        if (mask & (1u64 << cpu)) == 0 {
            cpu += 1;
            continue;
        }
        let first = cpu;
        while cpu + 1 < 64 && (mask & (1u64 << (cpu + 1))) != 0 {
            cpu += 1;
        }
        if cpu == first {
            ranges.push(first.to_string());
        } else if cpu == first + 1 {
            ranges.push(format!("{first},{cpu}"));
        } else {
            ranges.push(format!("{first}-{cpu}"));
        }
        cpu += 1;
    }
    Some(ranges.join(","))
}

/// Parses and canonicalizes an affinity spec, returning `Ok(None)` for `All`/`Default`/`*`/`""`.
pub fn canonicalize_affinity_spec(value: &str) -> Result<Option<String>, String> {
    let mask = affinity_string_to_mask(value)?;
    Ok(affinity_mask_to_string(mask))
}

/// Returns the canonical well-known Windows service account name, if matched.
pub fn well_known_account_name(account: &str) -> Option<&'static str> {
    if account.trim().is_empty()
        || account.eq_ignore_ascii_case("LocalSystem")
        || account.eq_ignore_ascii_case(r"NT AUTHORITY\SYSTEM")
    {
        Some("LocalSystem")
    } else if account.eq_ignore_ascii_case("LocalService")
        || account.eq_ignore_ascii_case(r"NT AUTHORITY\LocalService")
    {
        Some(r"NT AUTHORITY\LocalService")
    } else if account.eq_ignore_ascii_case("NetworkService")
        || account.eq_ignore_ascii_case(r"NT AUTHORITY\NetworkService")
    {
        Some(r"NT AUTHORITY\NetworkService")
    } else {
        None
    }
}

/// Returns `true` if `account` is the exact virtual service account `NT SERVICE\<service_name>`.
pub fn is_virtual_account(service_name: &str, account: &str) -> bool {
    account.eq_ignore_ascii_case(&format!(r"NT SERVICE\{service_name}"))
}

/// Returns `true` when `account` requires a password (neither well-known nor this service's virtual account).
pub fn account_requires_password(service_name: &str, account: &str) -> bool {
    well_known_account_name(account).is_none() && !is_virtual_account(service_name, account)
}

/// Normalizes `LocalSystem`/`LocalService`/`NetworkService` account names for SCM calls.
pub fn normalize_service_account(account: &str, for_change: bool) -> Option<String> {
    if account.eq_ignore_ascii_case("LocalSystem") {
        if for_change {
            Some("LocalSystem".to_owned())
        } else {
            None
        }
    } else if let Some(wk) = well_known_account_name(account) {
        Some(wk.to_owned())
    } else {
        Some(account.to_owned())
    }
}

/// Snapshot of a service's NSSM & native settings for pure `nssm dump` rendering.
#[derive(Debug, Clone, Default)]
pub struct NssmDumpServiceData {
    pub application: String,
    pub app_parameters: String,
    pub app_directory: String,
    pub default_exit_action: String,
    pub exit_code_actions: Vec<(String, String)>,
    pub hooks: Vec<(String, String, String)>,
    pub affinity: String,
    pub app_environment: Vec<String>,
    pub app_environment_extra: Vec<String>,
    pub no_console: u32,
    pub priority: String,
    pub restart_delay: u32,
    pub app_stdin: String,
    pub app_stdin_share_mode: u32,
    pub app_stdin_creation_disposition: u32,
    pub app_stdin_flags: u32,
    pub app_stdout: String,
    pub app_stdout_share_mode: u32,
    pub app_stdout_creation_disposition: u32,
    pub app_stdout_flags: u32,
    pub app_stdout_copy_and_truncate: u32,
    pub app_stderr: String,
    pub app_stderr_share_mode: u32,
    pub app_stderr_creation_disposition: u32,
    pub app_stderr_flags: u32,
    pub app_stderr_copy_and_truncate: u32,
    pub stop_method_skip: u32,
    pub stop_method_console: u32,
    pub stop_method_window: u32,
    pub stop_method_threads: u32,
    pub kill_process_tree: u32,
    pub throttle: u32,
    pub redirect_hook: u32,
    pub rotate_files: u32,
    pub rotate_online: u32,
    pub rotate_seconds: u32,
    pub rotate_bytes: u32,
    pub rotate_bytes_high: u32,
    pub rotate_delay: u32,
    pub timestamp_log: u32,
    pub depend_on_group: Vec<String>,
    pub depend_on_service: Vec<String>,
    pub description: String,
    pub display_name: String,
    pub service_environment: Vec<String>,
    pub object_name: String,
    pub start: String,
    pub service_type: String,
    pub is_native_only: bool,
}

/// Renders upstream-compatible `nssm dump <service>` command lines with passwords always
/// redacted as `"****"`, non-dumpable fields (`Application`, `ImagePath`, `Name`) omitted from
/// `set` lines, and cmd metacharacters escaped via [`nssm_core_quote`].
pub fn format_nssm_dump_lines(
    nssm_exe: &str,
    target_service_name: &str,
    data: &NssmDumpServiceData,
) -> Vec<String> {
    let q_nssm = nssm_core_quote(nssm_exe);
    let q_svc = nssm_core_quote(target_service_name);
    let mut lines = Vec::new();
    lines.push(format!(
        "{q_nssm} install {q_svc} {}",
        nssm_core_quote(&data.application)
    ));

    let push_str = |lines: &mut Vec<String>, name: &str, additional: Option<&str>, val: &str| {
        let q_val = nssm_core_quote(val);
        if let Some(sub) = additional {
            lines.push(format!(
                "{q_nssm} set {q_svc} {name} {} {q_val}",
                nssm_core_quote(sub)
            ));
        } else {
            lines.push(format!("{q_nssm} set {q_svc} {name} {q_val}"));
        }
    };
    let push_num = |lines: &mut Vec<String>, name: &str, val: u32, default: u32| {
        if val != default {
            lines.push(format!("{q_nssm} set {q_svc} {name} {val}"));
        }
    };
    let push_multi = |lines: &mut Vec<String>, name: &str, entries: &[String]| {
        for (idx, entry) in entries.iter().enumerate() {
            let prefix = if idx > 0 { "+" } else { ":" };
            push_str(lines, name, None, &format!("{prefix}{entry}"));
        }
    };

    if !data.is_native_only {
        if !data.app_parameters.is_empty() {
            push_str(&mut lines, "AppParameters", None, &data.app_parameters);
        }
        if !data.app_directory.is_empty() {
            push_str(&mut lines, "AppDirectory", None, &data.app_directory);
        }
        // AppExit: emit Default only when non-default, and only valid numeric exit codes.
        if !data.default_exit_action.is_empty()
            && !data.default_exit_action.eq_ignore_ascii_case("Restart")
            && let Some(canon) = canonical_exit_action(&data.default_exit_action)
        {
            push_str(&mut lines, "AppExit", Some("Default"), canon);
        }
        for (code, action) in &data.exit_code_actions {
            if !code.is_empty()
                && code.bytes().all(|b| b.is_ascii_digit())
                && let Some(canon) = canonical_exit_action(action)
            {
                push_str(&mut lines, "AppExit", Some(code), canon);
            }
        }
        // AppEvents: iterate in exact upstream order.
        for ev in HOOK_EVENTS_ORDER {
            for act in HOOK_ACTIONS_ORDER {
                if !crate::nssm::is_valid_hook_name(ev, act) {
                    continue;
                }
                if let Some((_, _, cmd)) = data.hooks.iter().find(|(e, a, c)| {
                    e.eq_ignore_ascii_case(ev) && a.eq_ignore_ascii_case(act) && !c.is_empty()
                }) {
                    push_str(&mut lines, "AppEvents", Some(&format!("{ev}/{act}")), cmd);
                }
            }
        }
        if let Ok(Some(canon_aff)) = canonicalize_affinity_spec(&data.affinity) {
            push_str(&mut lines, "AppAffinity", None, &canon_aff);
        }
        push_multi(&mut lines, "AppEnvironment", &data.app_environment);
        push_multi(&mut lines, "AppEnvironmentExtra", &data.app_environment_extra);
        push_num(&mut lines, "AppNoConsole", data.no_console, 0);
        if !data.priority.is_empty()
            && !data.priority.eq_ignore_ascii_case("NORMAL_PRIORITY_CLASS")
            && crate::nssm::priority_constant(&data.priority).is_some()
        {
            push_str(&mut lines, "AppPriority", None, &data.priority);
        }
        push_num(&mut lines, "AppRestartDelay", data.restart_delay, 0);
        if !data.app_stdin.is_empty() {
            push_str(&mut lines, "AppStdin", None, &data.app_stdin);
        }
        push_num(&mut lines, "AppStdinShareMode", data.app_stdin_share_mode, 2);
        push_num(
            &mut lines,
            "AppStdinCreationDisposition",
            data.app_stdin_creation_disposition,
            3,
        );
        push_num(
            &mut lines,
            "AppStdinFlagsAndAttributes",
            data.app_stdin_flags,
            128,
        );
        if !data.app_stdout.is_empty() {
            push_str(&mut lines, "AppStdout", None, &data.app_stdout);
        }
        push_num(
            &mut lines,
            "AppStdoutShareMode",
            data.app_stdout_share_mode,
            3,
        );
        push_num(
            &mut lines,
            "AppStdoutCreationDisposition",
            data.app_stdout_creation_disposition,
            4,
        );
        push_num(
            &mut lines,
            "AppStdoutFlagsAndAttributes",
            data.app_stdout_flags,
            128,
        );
        push_num(
            &mut lines,
            "AppStdoutCopyAndTruncate",
            data.app_stdout_copy_and_truncate,
            0,
        );
        if !data.app_stderr.is_empty() {
            push_str(&mut lines, "AppStderr", None, &data.app_stderr);
        }
        push_num(
            &mut lines,
            "AppStderrShareMode",
            data.app_stderr_share_mode,
            3,
        );
        push_num(
            &mut lines,
            "AppStderrCreationDisposition",
            data.app_stderr_creation_disposition,
            4,
        );
        push_num(
            &mut lines,
            "AppStderrFlagsAndAttributes",
            data.app_stderr_flags,
            128,
        );
        push_num(
            &mut lines,
            "AppStderrCopyAndTruncate",
            data.app_stderr_copy_and_truncate,
            0,
        );
        push_num(&mut lines, "AppStopMethodSkip", data.stop_method_skip, 0);
        push_num(
            &mut lines,
            "AppStopMethodConsole",
            data.stop_method_console,
            1500,
        );
        push_num(
            &mut lines,
            "AppStopMethodWindow",
            data.stop_method_window,
            1500,
        );
        push_num(
            &mut lines,
            "AppStopMethodThreads",
            data.stop_method_threads,
            1500,
        );
        push_num(&mut lines, "AppKillProcessTree", data.kill_process_tree, 1);
        push_num(&mut lines, "AppThrottle", data.throttle, 1500);
        push_num(&mut lines, "AppRedirectHook", data.redirect_hook, 0);
        push_num(&mut lines, "AppRotateFiles", data.rotate_files, 0);
        push_num(&mut lines, "AppRotateOnline", data.rotate_online, 0);
        push_num(&mut lines, "AppRotateSeconds", data.rotate_seconds, 0);
        push_num(&mut lines, "AppRotateBytes", data.rotate_bytes, 0);
        push_num(&mut lines, "AppRotateBytesHigh", data.rotate_bytes_high, 0);
        push_num(&mut lines, "AppRotateDelay", data.rotate_delay, 0);
        push_num(&mut lines, "AppTimestampLog", data.timestamp_log, 0);
    }

    push_multi(&mut lines, "DependOnGroup", &data.depend_on_group);
    push_multi(&mut lines, "DependOnService", &data.depend_on_service);
    if !data.description.is_empty() {
        push_str(&mut lines, "Description", None, &data.description);
    }
    if !data.display_name.is_empty()
        && !data.display_name.eq_ignore_ascii_case(target_service_name)
    {
        push_str(&mut lines, "DisplayName", None, &data.display_name);
    }
    push_multi(&mut lines, "Environment", &data.service_environment);

    // ObjectName: omit LocalSystem, normalize virtual accounts, and ALWAYS redact custom passwords.
    if !data.object_name.is_empty() && !data.object_name.eq_ignore_ascii_case("LocalSystem") {
        if data
            .object_name
            .to_ascii_lowercase()
            .starts_with(r"nt service\")
        {
            push_str(
                &mut lines,
                "ObjectName",
                None,
                &format!(r"NT Service\{target_service_name}"),
            );
        } else if let Some(wk) = well_known_account_name(&data.object_name) {
            push_str(&mut lines, "ObjectName", None, wk);
        } else {
            push_str(&mut lines, "ObjectName", Some(&data.object_name), "****");
        }
    }

    if !data.start.is_empty() {
        push_str(&mut lines, "Start", None, &data.start);
    }
    if !data.service_type.is_empty() && data.service_type != "?" {
        push_str(&mut lines, "Type", None, &data.service_type);
    }

    // Sanity check: never emit non-dumpable setting names on `set` lines.
    lines.retain(|line| {
        if let Some(after_set) = line.strip_prefix(&format!("{q_nssm} set {q_svc} ")) {
            let name = after_set.split_whitespace().next().unwrap_or("");
            let Some(desc) = find_nssm_setting(name) else {
                return false;
            };
            return !matches!(desc.name, "Application" | "ImagePath" | "Name");
        }
        true
    });

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dump_hooks_follow_upstream_order_and_omit_invalid_pairs() {
        let data = NssmDumpServiceData {
            application: "app.exe".to_owned(),
            hooks: vec![
                ("Rotate".to_owned(), "Post".to_owned(), "rp.cmd".to_owned()),
                ("Rotate".to_owned(), "Pre".to_owned(), "r.cmd".to_owned()),
                ("Power".to_owned(), "Resume".to_owned(), "pr.cmd".to_owned()),
                ("Power".to_owned(), "Change".to_owned(), "pc.cmd".to_owned()),
                ("Exit".to_owned(), "Post".to_owned(), "ep.cmd".to_owned()),
                ("Exit".to_owned(), "Pre".to_owned(), "bad-exit-pre.cmd".to_owned()),
                ("Stop".to_owned(), "Post".to_owned(), "bad-stop-post.cmd".to_owned()),
                ("Stop".to_owned(), "Pre".to_owned(), "sp.cmd".to_owned()),
                ("Start".to_owned(), "Post".to_owned(), "st-post.cmd".to_owned()),
                ("start".to_owned(), "pre".to_owned(), "st-pre.cmd".to_owned()),
            ],
            ..Default::default()
        };

        assert!(split_hook_name("Stop/Pre").is_some());
        assert!(split_hook_name("Stop/Post").is_none());

        let app_event_lines: Vec<String> = format_nssm_dump_lines("nssm.exe", "svc", &data)
            .into_iter()
            .filter(|line| line.contains(" AppEvents "))
            .collect();
        assert_eq!(
            app_event_lines,
            vec![
                "nssm.exe set svc AppEvents Start/Pre st-pre.cmd",
                "nssm.exe set svc AppEvents Start/Post st-post.cmd",
                "nssm.exe set svc AppEvents Stop/Pre sp.cmd",
                "nssm.exe set svc AppEvents Exit/Post ep.cmd",
                "nssm.exe set svc AppEvents Power/Change pc.cmd",
                "nssm.exe set svc AppEvents Power/Resume pr.cmd",
                "nssm.exe set svc AppEvents Rotate/Pre r.cmd",
                "nssm.exe set svc AppEvents Rotate/Post rp.cmd",
            ]
        );
    }
}
