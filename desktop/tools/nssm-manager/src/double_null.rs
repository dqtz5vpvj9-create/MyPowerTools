//! Double-NUL (`REG_MULTI_SZ`) buffer helpers matching `NssmManager.Compatibility/NssmDoubleNull.cs`.

/// Converts a slice of strings into a double-NUL-terminated block (`"\0\0"` when empty).
pub fn from_strings<S: AsRef<str>>(values: &[S]) -> String {
    if values.is_empty() {
        return "\0\0".to_string();
    }
    let mut out = String::new();
    for (idx, value) in values.iter().enumerate() {
        if idx > 0 {
            out.push('\0');
        }
        out.push_str(value.as_ref());
    }
    out.push_str("\0\0");
    out
}

/// Splits a double-NUL-terminated block into individual strings.
pub fn to_strings(block: &str) -> Vec<String> {
    let chars: Vec<char> = block.chars().collect();
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while offset < chars.len() && chars[offset] != '\0' {
        let mut end = offset;
        while end < chars.len() && chars[end] != '\0' {
            end += 1;
        }
        let item: String = chars[offset..end].iter().collect();
        entries.push(item);
        offset = end + 1;
    }
    entries
}

/// Converts a double-NUL block into CRLF-separated text while preserving the trailing NUL terminator pair.
pub fn format_double_null(dn: &str) -> String {
    if dn.is_empty() {
        return String::new();
    }
    let entries = to_strings(dn);
    if entries.is_empty() {
        return String::new();
    }
    entries.join("\r\n")
}

/// Converts CRLF/LF-separated text (skipping blank lines and stripping CR) into a double-NUL block.
pub fn unformat_double_null(formatted: &str) -> Option<String> {
    let source = formatted.split('\0').next().unwrap_or("");
    if source.is_empty() {
        return None;
    }
    let rows: Vec<String> = source
        .replace("\r\n", "\n")
        .split('\n')
        .filter(|row| !row.is_empty())
        .map(|row| row.replace('\r', ""))
        .collect();
    if rows.is_empty() {
        return None;
    }
    Some(from_strings(&rows))
}

/// Replaces any entry matching the prefix `append[..key_len]` or appends `append` if absent.
pub fn append_to_double_null(
    dn: &str,
    append: &str,
    key_len: usize,
    case_sensitive: bool,
) -> String {
    if append.is_empty() {
        return dn.to_string();
    }
    let char_len = append.chars().count();
    let effective_len = if key_len == 0 || key_len > char_len {
        char_len
    } else {
        key_len
    };
    let key: String = append.chars().take(effective_len).collect();
    let mut entries = to_strings(dn);
    let mut replaced = false;
    for entry in &mut entries {
        if starts_with_mode(entry, &key, case_sensitive) {
            *entry = append.to_string();
            replaced = true;
        }
    }
    if !replaced {
        entries.push(append.to_string());
    }
    from_strings(&entries)
}

/// Removes entries matching the prefix `remove[..key_len]`.
pub fn remove_from_double_null(
    dn: &str,
    remove: &str,
    key_len: usize,
    case_sensitive: bool,
) -> String {
    if remove.is_empty() {
        return dn.to_string();
    }
    let char_len = remove.chars().count();
    let effective_len = if key_len == 0 || key_len > char_len {
        char_len
    } else {
        key_len
    };
    let key: String = remove.chars().take(effective_len).collect();
    let mut entries = to_strings(dn);
    entries.retain(|entry| !starts_with_mode(entry, &key, case_sensitive));
    from_strings(&entries)
}

fn starts_with_mode(haystack: &str, needle: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        haystack.starts_with(needle)
    } else {
        let mut h = haystack.chars();
        for nc in needle.chars() {
            match h.next() {
                Some(hc) if hc.eq_ignore_ascii_case(&nc) => {}
                _ => return false,
            }
        }
        true
    }
}
