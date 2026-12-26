//! Pure cross-platform parsers and Windows locale/filename normalization helpers.
//!
//! Designed for deterministic offline testing with zero external commands or OS side effects.

#![cfg(feature = "backend")]

use std::collections::HashMap;

use crate::models::{
    FileSystemFilterInstanceSnapshot, StabilityEventSummary, SystemSignalSample,
    SystemSignalSummary, contains_ascii_ci, replace_case_insensitive,
};
use crate::time_util::parse_rfc3339_to_ticks;

pub const MAX_FLTMC_OUTPUT_BYTES: usize = 1024 * 1024;
pub const MAX_FILTER_INSTANCES: usize = 4096;

/// Decodes console/command output bytes across UTF-8 BOM, UTF-16LE/BE BOM, UTF-8,
/// and lossy fallback (for localized legacy Windows code pages).
pub fn decode_console_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Strips a leading UTF-8 BOM if present.
pub fn strip_bom(input: &str) -> &str {
    input.strip_prefix('\u{FEFF}').unwrap_or(input)
}

/// Checks an ASCII prefix case-insensitively without slicing on arbitrary UTF-8 boundaries.
pub fn has_ascii_prefix_ci(value: &str, prefix: &str) -> bool {
    value
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Strips a trailing `.exe` suffix case-insensitively (safe for Unicode paths/names).
pub fn strip_exe_suffix(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".exe") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// Replaces occurrences of `username` (Unicode case-insensitive) with `%USERNAME%`.
pub fn sanitize_path_with_user(value: &str, username: &str) -> String {
    let trimmed = username.trim();
    if trimmed.is_empty() {
        return value.to_string();
    }
    replace_case_insensitive(value, trimmed, "%USERNAME%")
}

/// Normalizes a Windows system directory path into an uppercased drive root like `C:\`.
pub fn normalize_drive_root(path: &str) -> String {
    let mut trimmed = path.trim();
    if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix(r"\??\"))
    {
        trimmed = rest;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        return format!("{letter}:\\");
    }
    trimmed.chars().take(3).collect::<String>().to_ascii_uppercase()
}

/// Resolves a driver `ImagePath` across localized Windows roots, NT object prefixes,
/// forward slashes, quotes, and Unicode filenames.
pub fn resolve_driver_path(
    service_name: &str,
    configured: Option<&str>,
    windows_dir: &str,
    system_drive: Option<&str>,
    program_files: Option<&str>,
) -> String {
    let win_dir = windows_dir.trim().trim_end_matches(['\\', '/']);
    let win_root = if win_dir.is_empty() {
        r"C:\Windows"
    } else {
        win_dir
    };
    let sys_drive = system_drive
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches(['\\', '/']).to_string())
        .unwrap_or_else(|| {
            let root = normalize_drive_root(win_root);
            root.trim_end_matches('\\').to_string()
        });

    let mut raw = configured.unwrap_or("").trim();
    if let Some(stripped) = raw.strip_prefix('"') {
        if let Some(end_quote) = stripped.find('"') {
            raw = &stripped[..end_quote];
        } else {
            raw = stripped;
        }
    }
    let raw = raw.trim();
    if raw.is_empty() {
        return join_win_path(win_root, &format!(r"System32\drivers\{service_name}.sys"));
    }

    let mut path = replace_case_insensitive(raw, "%SystemRoot%", win_root);
    path = replace_case_insensitive(&path, "%WinDir%", win_root);
    path = replace_case_insensitive(&path, "%SystemDrive%", &sys_drive);
    if let Some(pf) = program_files.map(str::trim).filter(|s| !s.is_empty()) {
        path = replace_case_insensitive(&path, "%ProgramFiles%", pf.trim_end_matches(['\\', '/']));
    }

    if let Some(rest) = path
        .strip_prefix(r"\??\")
        .or_else(|| path.strip_prefix(r"\\?\"))
    {
        path = rest.to_string();
    }

    if has_ascii_prefix_ci(&path, r"\SystemRoot\") || has_ascii_prefix_ci(&path, "/SystemRoot/") {
        return join_win_path(win_root, &path[12..]);
    }
    if has_ascii_prefix_ci(&path, r"System32\") || has_ascii_prefix_ci(&path, "System32/") {
        return join_win_path(win_root, &path);
    }
    if has_ascii_prefix_ci(&path, r"\System32\") || has_ascii_prefix_ci(&path, "/System32/") {
        return join_win_path(win_root, &path[1..]);
    }

    let bytes = path.as_bytes();
    let is_drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let is_unc = path.starts_with(r"\\") || path.starts_with("//");
    if is_drive_abs || is_unc {
        return path.replace('/', "\\");
    }

    join_win_path(win_root, &path)
}

fn join_win_path(base: &str, relative: &str) -> String {
    let b = base.trim_end_matches(['\\', '/']).replace('/', "\\");
    let r = relative.trim_start_matches(['\\', '/']).replace('/', "\\");
    if r.is_empty() {
        b
    } else {
        format!(r"{b}\{r}")
    }
}

/// Computes the privacy-preserving NT/DOS path prefix bucket matching legacy `PathGroup`,
/// including extended-length `\\?\`, `\\?\UNC\`, `\??\`, and Unicode directory names.
pub fn path_group_of(path: &str) -> String {
    let mut norm = path.trim().replace('/', "\\");
    if has_ascii_prefix_ci(&norm, r"\\?\UNC\") {
        norm = format!(r"\\{}", &norm[8..]);
    } else if norm.starts_with(r"\\?\") || norm.starts_with(r"\??\") {
        norm = norm[4..].to_string();
    }

    let parts: Vec<&str> = norm
        .split('\\')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return "(empty)".to_string();
    }
    let keep = if parts[0].eq_ignore_ascii_case("Device") {
        if parts.len() >= 2
            && (parts[1].eq_ignore_ascii_case("NamedPipe")
                || parts[1].eq_ignore_ascii_case("Mailslot"))
        {
            parts.len().min(2)
        } else if parts.len() >= 2 && parts[1].eq_ignore_ascii_case("Mup") {
            parts.len().min(4)
        } else {
            parts.len().min(3)
        }
    } else if parts[0].ends_with(':') {
        parts.len().min(2)
    } else if parts[0] == "?" {
        parts.len().min(3)
    } else {
        parts.len().min(2)
    };
    format!("\\{}", parts[..keep].join("\\"))
}

/// Decodes Windows `FILE_ACCESS_MASK` flags into a readable summary.
pub fn decode_file_access(access: u32) -> String {
    const FLAGS: [(u32, &str); 14] = [
        (0x0000_0001, "ReadData"),
        (0x0000_0002, "WriteData"),
        (0x0000_0004, "AppendData"),
        (0x0000_0008, "ReadEA"),
        (0x0000_0010, "WriteEA"),
        (0x0000_0020, "Execute"),
        (0x0000_0040, "DeleteChild"),
        (0x0000_0080, "ReadAttributes"),
        (0x0000_0100, "WriteAttributes"),
        (0x0001_0000, "Delete"),
        (0x0002_0000, "ReadControl"),
        (0x0004_0000, "WriteDac"),
        (0x0008_0000, "WriteOwner"),
        (0x0010_0000, "Synchronize"),
    ];
    let mut rights = Vec::new();
    for (flag, name) in FLAGS {
        if (access & flag) != 0 {
            rights.push(name);
        }
    }
    let decoded = if rights.is_empty() {
        "NoneOrSpecial".to_string()
    } else {
        rights.join("+")
    };
    if access == 0x0012_0089 {
        format!("FileGenericRead ({decoded})")
    } else {
        decoded
    }
}

/// Column spans in **Unicode scalar (`char`) indices** (never raw UTF-8 byte indices)
/// matching Windows `fltmc.exe` fixed-column output across locales and Unicode names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FltmcColumns {
    volume: usize,
    altitude: usize,
    instance: usize,
    frame: usize,
    status: usize,
}

const FILTER_HEADERS: &[&str] = &["filter", "筛选器", "篩選器", "フィルター", "filtre"];
const VOLUME_HEADERS: &[&str] = &[
    "volume name",
    "volumename",
    "卷名",
    "磁碟區名稱",
    "ボリューム名",
    "nom du volume",
];
const ALTITUDE_HEADERS: &[&str] = &["altitude", "高度", "海拔", "höhe"];
const INSTANCE_HEADERS: &[&str] = &[
    "instance name",
    "instanzname",
    "实例名",
    "執行個體名稱",
    "インスタンス名",
    "nom d'instance",
    "nom d’instance",
];
const FRAME_HEADERS: &[&str] = &["frame", "框架", "フレーム", "trame"];
const STATUS_HEADERS: &[&str] = &["vlstatus", "status", "状态", "狀態", "状態", "statut"];

/// Parses `fltmc.exe instances` stdout using Unicode-safe fixed-column offsets with
/// separator-line and whitespace fallbacks for localized Windows output.
pub fn parse_fltmc_instances(
    output: &str,
    username: &str,
) -> Vec<FileSystemFilterInstanceSnapshot> {
    let cleaned = strip_bom(output);
    if cleaned.len() > MAX_FLTMC_OUTPUT_BYTES {
        return Vec::new();
    }

    let lines: Vec<&str> = cleaned
        .split(['\r', '\n'])
        .filter(|l| !l.trim().is_empty())
        .collect();

    let (header_idx, cols_from_header, header_is_wide) = detect_header_columns(&lines);
    let sep_cols = detect_separator_columns(&lines);
    // Prefer separator-line column spans whenever a header contains wide CJK characters
    // or when the separator gives exact display-width positions.
    let (fixed_cols, use_display_width) = match (cols_from_header, sep_cols) {
        (Some(_), Some(sep)) if header_is_wide => (Some(sep), true),
        (Some(hdr), _) => (Some(hdr), header_is_wide),
        (None, Some(sep)) => (Some(sep), true),
        (None, None) => (None, false),
    };

    let mut rows = Vec::new();
    for (idx, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches([' ', '\t']);
        let trimmed_start = line.trim_start();
        if header_idx == Some(idx) || is_separator_line(trimmed_start) || is_header_line(trimmed_start)
        {
            continue;
        }

        let (filter_name, volume_name, altitude, instance_name, frame, volume_status) =
            if let Some(cols) = fixed_cols {
                let primary = if use_display_width {
                    slice_display_width_cols(line, cols)
                } else {
                    slice_char_cols(line, cols)
                };
                if parse_finite_altitude(&primary.2).is_some() {
                    primary
                } else {
                    let fallback = if use_display_width {
                        slice_char_cols(line, cols)
                    } else if let Some(header_line) =
                        header_idx.and_then(|hi| lines.get(hi).copied())
                        && let Some(dw_cols) = detect_header_columns_display_width(header_line)
                    {
                        slice_display_width_cols(line, dw_cols)
                    } else {
                        slice_display_width_cols(line, cols)
                    };
                    if parse_finite_altitude(&fallback.2).is_some() {
                        fallback
                    } else {
                        continue;
                    }
                }
            } else {
                let vals: Vec<&str> = trimmed_start.split_whitespace().collect();
                if vals.len() < 5 {
                    continue;
                }
                (
                    vals[0].to_string(),
                    vals[1].to_string(),
                    vals[2].to_string(),
                    vals[3].to_string(),
                    vals[4].to_string(),
                    vals.get(5).copied().unwrap_or("").to_string(),
                )
            };

        if filter_name.is_empty()
            || volume_name.is_empty()
            || parse_finite_altitude(&altitude).is_none()
        {
            continue;
        }
        rows.push(FileSystemFilterInstanceSnapshot {
            filter_name,
            volume_name: sanitize_path_with_user(&volume_name, username),
            altitude,
            instance_name,
            frame,
            volume_status,
        });
        if rows.len() >= MAX_FILTER_INSTANCES {
            break;
        }
    }
    rows
}

fn parse_finite_altitude(value: &str) -> Option<f64> {
    let parsed = value.trim().parse::<f64>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn is_separator_line(trimmed: &str) -> bool {
    let mut saw_dash = false;
    for ch in trimmed.chars() {
        if ch == '-' || ch == '─' {
            saw_dash = true;
        } else if !ch.is_whitespace() {
            return false;
        }
    }
    saw_dash
}

fn is_header_line(trimmed: &str) -> bool {
    let lower = trimmed.to_lowercase();
    FILTER_HEADERS.iter().any(|h| lower.starts_with(h))
        && (VOLUME_HEADERS.iter().any(|h| lower.contains(h))
            || ALTITUDE_HEADERS.iter().any(|h| lower.contains(h)))
}

fn detect_header_columns(lines: &[&str]) -> (Option<usize>, Option<FltmcColumns>, bool) {
    for (idx, line) in lines.iter().enumerate() {
        let lower = line.to_lowercase();
        if !FILTER_HEADERS
            .iter()
            .any(|h| lower.trim_start().starts_with(h))
        {
            continue;
        }
        let has_wide = line.chars().any(|c| char_display_width(c) > 1);
        let find_char_col = |keys: &[&str]| -> Option<usize> {
            keys.iter()
                .filter_map(|k| find_char_offset_ci(line, k))
                .min()
        };
        let v = find_char_col(VOLUME_HEADERS);
        let a = find_char_col(ALTITUDE_HEADERS);
        let i = find_char_col(INSTANCE_HEADERS);
        let f = find_char_col(FRAME_HEADERS);
        let s = find_char_col(STATUS_HEADERS);
        if let (Some(v), Some(a), Some(i), Some(f), Some(s)) = (v, a, i, f, s)
            && v > 0
            && a > v
            && i > a
            && f > i
            && s > f
        {
            return (
                Some(idx),
                Some(FltmcColumns {
                    volume: v,
                    altitude: a,
                    instance: i,
                    frame: f,
                    status: s,
                }),
                has_wide,
            );
        }
        // Only treat an incomplete prefix match as a localized header if it actually
        // contains secondary header tokens or is immediately followed by a separator line.
        let followed_by_separator = lines
            .get(idx + 1)
            .is_some_and(|next| is_separator_line(next.trim_start()));
        if followed_by_separator || is_header_line(line.trim_start()) {
            return (Some(idx), None, has_wide);
        }
    }
    (None, None, false)
}

fn slice_char_cols(line: &str, cols: FltmcColumns) -> (String, String, String, String, String, String) {
    (
        read_col_chars(line, 0, cols.volume),
        read_col_chars(line, cols.volume, cols.altitude),
        read_col_chars(line, cols.altitude, cols.instance),
        read_col_chars(line, cols.instance, cols.frame),
        read_col_chars(line, cols.frame, cols.status),
        read_col_chars(line, cols.status, usize::MAX),
    )
}

fn slice_display_width_cols(
    line: &str,
    cols: FltmcColumns,
) -> (String, String, String, String, String, String) {
    (
        read_col_display_width(line, 0, cols.volume),
        read_col_display_width(line, cols.volume, cols.altitude),
        read_col_display_width(line, cols.altitude, cols.instance),
        read_col_display_width(line, cols.instance, cols.frame),
        read_col_display_width(line, cols.frame, cols.status),
        read_col_display_width(line, cols.status, usize::MAX),
    )
}

fn detect_header_columns_display_width(line: &str) -> Option<FltmcColumns> {
    let find_dw_col = |keys: &[&str]| -> Option<usize> {
        keys.iter()
            .filter_map(|k| {
                let char_off = find_char_offset_ci(line, k)?;
                Some(display_width_prefix(line, char_off))
            })
            .min()
    };
    let v = find_dw_col(VOLUME_HEADERS)?;
    let a = find_dw_col(ALTITUDE_HEADERS)?;
    let i = find_dw_col(INSTANCE_HEADERS)?;
    let f = find_dw_col(FRAME_HEADERS)?;
    let s = find_dw_col(STATUS_HEADERS)?;
    if v > 0 && a > v && i > a && f > i && s > f {
        Some(FltmcColumns {
            volume: v,
            altitude: a,
            instance: i,
            frame: f,
            status: s,
        })
    } else {
        None
    }
}

fn detect_separator_columns(lines: &[&str]) -> Option<FltmcColumns> {
    for line in lines {
        let trimmed = line.trim_start();
        if !is_separator_line(trimmed) {
            continue;
        }
        let mut starts = Vec::new();
        let mut in_dash = false;
        for (char_idx, ch) in line.chars().enumerate() {
            let is_dash = ch == '-' || ch == '─';
            if is_dash && !in_dash {
                starts.push(char_idx);
                in_dash = true;
            } else if !is_dash {
                in_dash = false;
            }
        }
        if starts.len() >= 6 && starts[1] > 0 {
            return Some(FltmcColumns {
                volume: starts[1],
                altitude: starts[2],
                instance: starts[3],
                frame: starts[4],
                status: starts[5],
            });
        }
    }
    None
}

fn find_char_offset_ci(line: &str, needle_lower: &str) -> Option<usize> {
    let needle_chars: Vec<char> = needle_lower.chars().collect();
    if needle_chars.is_empty() {
        return None;
    }
    let mut folded_chars: Vec<char> = Vec::new();
    let mut char_origins: Vec<usize> = Vec::new();
    for (char_idx, ch) in line.chars().enumerate() {
        for lc in ch.to_lowercase() {
            folded_chars.push(lc);
            char_origins.push(char_idx);
        }
    }
    folded_chars
        .windows(needle_chars.len())
        .position(|w| w == needle_chars.as_slice())
        .map(|pos| char_origins[pos])
}

fn read_col_chars(line: &str, start: usize, end: usize) -> String {
    if end <= start {
        return String::new();
    }
    line.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect::<String>()
        .trim()
        .to_string()
}

fn read_col_display_width(line: &str, start: usize, end: usize) -> String {
    if end <= start {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for ch in line.chars() {
        let w = char_display_width(ch);
        let next = col + w;
        if col >= start && col < end {
            out.push(ch);
        }
        if next >= end {
            break;
        }
        col = next;
    }
    out.trim().to_string()
}

fn display_width_prefix(line: &str, char_count: usize) -> usize {
    line.chars().take(char_count).map(char_display_width).sum()
}

fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    let wide = matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x20000..=0x2FFFD
            | 0x30000..=0x3FFFD
    );
    if wide { 2 } else { 1 }
}

/// Parsed row from `nvidia-smi --query-gpu=... --format=csv,noheader,nounits`.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedGpuRow {
    pub index: i32,
    pub name: String,
    pub uuid: String,
    pub driver_version: String,
    pub gpu_utilization_percent: Option<f64>,
    pub memory_utilization_percent: Option<f64>,
    pub memory_total_mib: Option<u64>,
    pub memory_used_mib: Option<u64>,
    pub temperature_celsius: Option<f64>,
}

/// Parses RFC-4180 CSV output from `nvidia-smi`, handling quoted commas, doubled quotes,
/// `[Not Supported]` / `N/A`, and tracking rejected malformed rows.
pub fn parse_nvidia_smi_csv(output: &str) -> (Vec<ParsedGpuRow>, usize) {
    let mut rows = Vec::new();
    let mut rejected = 0usize;
    for raw in strip_bom(output).lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let fields = parse_csv_line(line);
        if fields.len() < 9 {
            rejected += 1;
            continue;
        }
        let Ok(index) = fields[0].parse::<i32>() else {
            rejected += 1;
            continue;
        };
        rows.push(ParsedGpuRow {
            index,
            name: fields[1].clone(),
            uuid: fields[2].clone(),
            driver_version: fields[3].clone(),
            gpu_utilization_percent: parse_opt_f64(&fields[4]),
            memory_utilization_percent: parse_opt_f64(&fields[5]),
            memory_total_mib: parse_opt_u64(&fields[6]),
            memory_used_mib: parse_opt_u64(&fields[7]),
            temperature_celsius: parse_opt_f64(&fields[8]),
        });
    }
    (rows, rejected)
}

/// Parses a single RFC-4180 CSV line with doubled-quote escaping.
pub fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            if quoted && chars.peek() == Some(&'"') {
                current.push('"');
                let _ = chars.next();
            } else {
                quoted = !quoted;
            }
        } else if ch == ',' && !quoted {
            fields.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(ch);
        }
    }
    fields.push(current.trim().to_string());
    fields
}

fn parse_opt_f64(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("n/a")
        || trimmed.starts_with('[')
    {
        return None;
    }
    let v = trimmed.parse::<f64>().ok()?;
    v.is_finite().then_some(v)
}

fn parse_opt_u64(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("n/a")
        || trimmed.starts_with('[')
    {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// Parsed reliability event record from `wevtutil qe ... /f:xml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReliabilityEvent {
    pub provider: String,
    pub event_id: i32,
    pub level: i32,
    pub created_ticks: Option<i64>,
}

/// Parses `wevtutil` XML output with strict tag/attribute boundary matching and entity unescaping.
pub fn parse_event_xml(output: &str) -> Vec<ParsedReliabilityEvent> {
    let mut out = Vec::new();
    let mut rest = strip_bom(output);
    while let Some(start) = find_tag_start(rest, "<Event") {
        let after = &rest[start..];
        let Some(end_rel) = after.find("</Event>") else {
            break;
        };
        let block = &after[..end_rel + 8];
        rest = &after[end_rel + 8..];

        let provider = extract_attr(block, "<Provider", "Name")
            .map(|s| unescape_xml(&s))
            .unwrap_or_default();
        let event_id = extract_tag_text(block, "EventID")
            .map(|s| unescape_xml(s.trim()))
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        let level = extract_tag_text(block, "Level")
            .map(|s| unescape_xml(s.trim()))
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        let created_ticks = extract_attr(block, "<TimeCreated", "SystemTime")
            .map(|s| unescape_xml(&s))
            .and_then(|s| parse_rfc3339_to_ticks(&s));
        out.push(ParsedReliabilityEvent {
            provider,
            event_id,
            level,
            created_ticks,
        });
    }
    out
}

fn find_tag_start(haystack: &str, prefix: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(prefix) {
        let pos = offset + rel;
        let after_pos = pos + prefix.len();
        let next = haystack[after_pos..].chars().next();
        if matches!(next, Some('>' | '/' | ' ' | '\t' | '\r' | '\n')) {
            return Some(pos);
        }
        offset = after_pos;
    }
    None
}

fn extract_attr(block: &str, tag_prefix: &str, attr_name: &str) -> Option<String> {
    let t_idx = find_tag_start(block, tag_prefix)?;
    let tag_rest = &block[t_idx + tag_prefix.len()..];
    let tag_end = tag_rest.find('>')?;
    let tag = &tag_rest[..tag_end];
    for quote in ['\'', '"'] {
        let pat = format!("{attr_name}={quote}");
        let mut search_from = 0usize;
        while let Some(rel) = tag[search_from..].find(&pat) {
            let a_idx = search_from + rel;
            let boundary_ok = a_idx == 0
                || tag[..a_idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            if boundary_ok {
                let val_rest = &tag[a_idx + pat.len()..];
                if let Some(close) = val_rest.find(quote) {
                    return Some(val_rest[..close].to_string());
                }
                return None;
            }
            search_from = a_idx + pat.len();
        }
    }
    None
}

fn extract_tag_text<'a>(block: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = find_tag_start(block, &open)?;
    let after = &block[start + open.len()..];
    let gt = after.find('>')?;
    if gt > 0 && after.as_bytes()[gt - 1] == b'/' {
        return None;
    }
    let content = &after[gt + 1..];
    let end = content.find(&close)?;
    Some(&content[..end])
}

fn unescape_xml(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                if let Ok(code) = u32::from_str_radix(&entity[2..], 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            _ if entity.starts_with('#') => {
                if let Ok(code) = entity[1..].parse::<u32>()
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            _ => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Aggregates parsed reliability events inside `[cutoff_ticks, ..)` into `StabilityEventSummary`.
pub fn summarize_stability_events(
    events: &[ParsedReliabilityEvent],
    cutoff_ticks: i64,
    window_label: impl Into<String>,
) -> StabilityEventSummary {
    let mut groups: HashMap<(String, i32, i32), i32> = HashMap::new();
    for ev in events {
        if ev.created_ticks.is_some_and(|t| t >= cutoff_ticks) {
            *groups
                .entry((ev.provider.clone(), ev.event_id, ev.level))
                .or_insert(0) += 1;
        }
    }
    let mut hardware = 0;
    let mut storage = 0;
    let mut display = 0;
    let mut exhaustion = 0;
    let mut hang = 0;
    let mut relevant: Vec<(String, i32)> = Vec::new();
    for ((provider, event_id, level), count) in groups {
        let is_whea = contains_ascii_ci(&provider, "WHEA")
            && matches!(level, 1 | 2)
            && matches!(event_id, 1 | 18 | 20 | 46);
        let is_storage = (contains_ascii_ci(&provider, "disk")
            || contains_ascii_ci(&provider, "stor")
            || contains_ascii_ci(&provider, "nvme")
            || contains_ascii_ci(&provider, "ntfs")
            || contains_ascii_ci(&provider, "volmgr"))
            && (matches!(level, 1 | 2)
                || matches!(
                    event_id,
                    7 | 9 | 11 | 15 | 51 | 55 | 57 | 129 | 140 | 153 | 157
                ));
        let is_display = (contains_ascii_ci(&provider, "display")
            || contains_ascii_ci(&provider, "nvlddmkm")
            || contains_ascii_ci(&provider, "amdkmdag")
            || contains_ascii_ci(&provider, "igfx"))
            && (event_id == 4101 || matches!(level, 1 | 2));
        let is_exhaust = event_id == 2004 || contains_ascii_ci(&provider, "Resource-Exhaustion");
        let is_hang = event_id == 1002 || contains_ascii_ci(&provider, "Application Hang");
        if is_whea {
            hardware += count;
        }
        if is_storage {
            storage += count;
        }
        if is_display {
            display += count;
        }
        if is_exhaust {
            exhaustion += count;
        }
        if is_hang {
            hang += count;
        }
        if is_whea || is_storage || is_display || is_exhaust || is_hang {
            relevant.push((format!("{provider}#{event_id}/L{level} ×{count}"), count));
        }
    }
    relevant.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    StabilityEventSummary {
        hardware_error_count: hardware,
        storage_error_count: storage,
        display_reset_count: display,
        resource_exhaustion_count: exhaustion,
        application_hang_count: hang,
        providers: relevant.into_iter().take(8).map(|(s, _)| s).collect(),
        window: window_label.into(),
    }
}

/// Summarizes complete aligned PDH signal samples into `SystemSignalSummary`.
pub fn summarize_system_signals(samples: &[SystemSignalSample]) -> Option<SystemSignalSummary> {
    if samples.is_empty() {
        return None;
    }
    let cpu_vals: Vec<f64> = samples.iter().map(|s| s.total_cpu_percent).collect();
    let dpc_irq_vals: Vec<f64> = samples
        .iter()
        .map(|s| s.dpc_percent + s.interrupt_percent)
        .collect();
    Some(SystemSignalSummary {
        average_cpu_percent: round2(avg(&cpu_vals)),
        peak_cpu_percent: round2(max_val(&cpu_vals)),
        p95_cpu_percent: round2(p95(&cpu_vals)),
        average_processor_queue_length: round3(avg(
            &samples
                .iter()
                .map(|s| s.processor_queue_length)
                .collect::<Vec<_>>(),
        )),
        peak_processor_queue_length: round3(max_val(
            &samples
                .iter()
                .map(|s| s.processor_queue_length)
                .collect::<Vec<_>>(),
        )),
        average_dpc_interrupt_percent: round3(avg(&dpc_irq_vals)),
        peak_dpc_interrupt_percent: round3(max_val(&dpc_irq_vals)),
        average_pages_input_per_second: round3(avg(
            &samples
                .iter()
                .map(|s| s.pages_input_per_second)
                .collect::<Vec<_>>(),
        )),
        peak_pages_input_per_second: round3(max_val(
            &samples
                .iter()
                .map(|s| s.pages_input_per_second)
                .collect::<Vec<_>>(),
        )),
        average_disk_busy_percent: round3(avg(
            &samples
                .iter()
                .map(|s| s.disk_busy_percent)
                .collect::<Vec<_>>(),
        )),
        peak_disk_busy_percent: round3(max_val(
            &samples
                .iter()
                .map(|s| s.disk_busy_percent)
                .collect::<Vec<_>>(),
        )),
        average_disk_latency_milliseconds: round3(avg(
            &samples
                .iter()
                .map(|s| s.disk_latency_milliseconds)
                .collect::<Vec<_>>(),
        )),
        peak_disk_latency_milliseconds: round3(max_val(
            &samples
                .iter()
                .map(|s| s.disk_latency_milliseconds)
                .collect::<Vec<_>>(),
        )),
        peak_disk_queue_length: round3(max_val(
            &samples
                .iter()
                .map(|s| s.disk_queue_length)
                .collect::<Vec<_>>(),
        )),
        average_disk_bytes_per_second: round3(avg(
            &samples
                .iter()
                .map(|s| s.disk_bytes_per_second)
                .collect::<Vec<_>>(),
        )),
    })
}

fn avg(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        0.0
    } else {
        vals.iter().sum::<f64>() / vals.len() as f64
    }
}

fn max_val(vals: &[f64]) -> f64 {
    vals.iter().copied().fold(0.0f64, f64::max)
}

fn p95(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round3(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}
