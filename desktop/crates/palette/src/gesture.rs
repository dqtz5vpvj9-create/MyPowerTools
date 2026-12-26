//! Keyboard shortcut parsing, normalization, platform display, conflict detection, and
//! schema-v1 export/import validation matching `KeyboardShortcutGesture.cs` and
//! `docs/SHORTCUT_CENTER.md`.

use cpui::{Key, KeyCode, Mods, Shortcut};
use serde_json::{Value, json};

pub const MOD_ALT: u32 = 0x0001;
pub const MOD_CONTROL: u32 = 0x0002;
pub const MOD_SHIFT: u32 = 0x0004;
pub const MOD_WIN: u32 = 0x0008;

/// All supported per-platform binding targets in `ShortcutDefinition`.
pub const PLATFORMS: [&str; 3] = ["windows", "macos", "linux"];

/// A platform-qualified shortcut binding matching `ShortcutBinding` in `hotkeys.json`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShortcutBinding {
    pub gesture: String,
    pub platform: String,
}

impl ShortcutBinding {
    pub fn to_json(&self) -> Value {
        json!({
            "gesture": self.gesture,
            "platform": self.platform,
        })
    }
}

/// A parsed and canonically normalized keyboard gesture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGesture {
    pub modifiers: u32,
    pub key: String,
    pub normalized: String,
}

/// Returns the default platform name for the current build target.
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "windows"
    }
}

/// Validates and normalizes a platform tag (`all`, `windows`, `macos`, `linux`).
pub fn normalize_platform(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" | "all" => Ok("all".to_owned()),
        "windows" | "win" => Ok("windows".to_owned()),
        "macos" | "mac" | "darwin" => Ok("macos".to_owned()),
        "linux" => Ok("linux".to_owned()),
        _ => Err(format!("未知平台标识：{raw}（仅支持 all / windows / macos / linux）")),
    }
}

/// Returns a concise Chinese display label for a platform tag.
pub fn platform_label(platform: &str) -> &'static str {
    match platform {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        _ => "全部平台",
    }
}

/// Parses a `"Ctrl+Alt+Shift+Win+Key"` gesture into canonical normalized form.
///
/// Matches `KeyboardShortcutGesture.TryParse`: `Cmd`/`Command`/`Meta`/`Windows`/`Win` all
/// canonicalize to `Win`, and modifiers are emitted in `Ctrl+Alt+Shift+Win+<Key>` order.
pub fn parse_gesture(raw: &str) -> Result<ParsedGesture, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("快捷键不能为空。".to_owned());
    }

    let mut modifiers = 0u32;
    let mut key_token: Option<&str> = None;
    for token in trimmed.split('+').map(str::trim).filter(|t| !t.is_empty()) {
        if let Some(flag) = parse_modifier(token) {
            modifiers |= flag;
            continue;
        }
        if key_token.is_some() {
            return Err(format!("快捷键“{trimmed}”包含多个主键；请每行填写一个组合键。"));
        }
        key_token = Some(token);
    }

    // Handle trailing literal '+' (e.g. "Ctrl++"), while rejecting incomplete "Ctrl+".
    let token = match key_token {
        Some(t) => t,
        None if trimmed.ends_with("++") && modifiers != 0 => "+",
        None => return Err(format!("快捷键“{trimmed}”缺少主键。")),
    };

    let key = normalize_key_token(token)?;
    let normalized = format_normalized(modifiers, &key);
    Ok(ParsedGesture {
        modifiers,
        key,
        normalized,
    })
}

/// Convenience wrapper returning only the canonical normalized gesture string.
pub fn normalize_gesture(raw: &str) -> Result<String, String> {
    parse_gesture(raw).map(|g| g.normalized)
}

/// Formats a canonical gesture for display on `platform`.
///
/// On `macos`, `Win+` is displayed as `Cmd+` to preserve existing `ShortcutConfigurationClient`
/// semantics.
pub fn display_gesture(canonical: &str, platform: &str) -> String {
    if platform.eq_ignore_ascii_case("macos") {
        let mut out = Vec::new();
        for part in canonical.split('+') {
            if part.eq_ignore_ascii_case("Win") {
                out.push("Cmd");
            } else {
                out.push(part);
            }
        }
        out.join("+")
    } else {
        canonical.to_owned()
    }
}

/// Converts a `cpui::Shortcut` captured during key recording into a canonical gesture string.
///
/// Returns `None` for unsupported editing pseudo-keys (`SelectAll`, `Copy`, etc.) or whitespace
/// character keys.
pub fn from_cpui_shortcut(shortcut: Shortcut) -> Option<String> {
    let mut modifiers = 0u32;
    if shortcut.mods.ctrl {
        modifiers |= MOD_CONTROL;
    }
    if shortcut.mods.alt {
        modifiers |= MOD_ALT;
    }
    if shortcut.mods.shift {
        modifiers |= MOD_SHIFT;
    }
    if shortcut.mods.cmd {
        modifiers |= MOD_WIN;
    }

    let key = match shortcut.key {
        KeyCode::Char(ch) => {
            if ch.is_whitespace() {
                return None;
            }
            if ch.is_ascii_alphabetic() {
                ch.to_ascii_uppercase().to_string()
            } else if ch.is_ascii_digit() {
                ch.to_string()
            } else {
                punctuation_to_oem(ch)?.to_owned()
            }
        }
        KeyCode::Named(named) => cpui_key_name(named)?.to_owned(),
    };

    Some(format_normalized(modifiers, &key))
}

/// Converts a standalone `cpui::Key` (with optional Shift/Command state) into a canonical gesture.
pub fn from_cpui_key(key: Key, ctrl: bool, alt: bool, shift: bool, cmd: bool) -> Option<String> {
    let name = cpui_key_name(key)?;
    let mut modifiers = 0u32;
    if ctrl {
        modifiers |= MOD_CONTROL;
    }
    if alt {
        modifiers |= MOD_ALT;
    }
    if shift {
        modifiers |= MOD_SHIFT;
    }
    if cmd {
        modifiers |= MOD_WIN;
    }
    Some(format_normalized(modifiers, name))
}

/// Converts a canonical or raw gesture string into a `cpui::Shortcut`, if representable.
///
/// Returns `None` for invalid gestures or keys outside `cpui::Key` (such as `F13..=F24`).
pub fn to_cpui_shortcut(raw: &str) -> Option<Shortcut> {
    let parsed = parse_gesture(raw).ok()?;
    let mods = Mods {
        cmd: parsed.modifiers & MOD_WIN != 0,
        ctrl: parsed.modifiers & MOD_CONTROL != 0,
        alt: parsed.modifiers & MOD_ALT != 0,
        shift: parsed.modifiers & MOD_SHIFT != 0,
    };
    let key = if parsed.key.len() == 1 {
        let ch = parsed.key.chars().next()?;
        if ch.is_ascii_alphabetic() {
            KeyCode::Char(ch.to_ascii_lowercase())
        } else if ch.is_ascii_digit() {
            KeyCode::Char(ch)
        } else {
            return None;
        }
    } else if let Some(ch) = oem_to_punctuation(&parsed.key) {
        KeyCode::Char(ch)
    } else {
        KeyCode::Named(name_to_cpui_key(&parsed.key)?)
    };
    Some(Shortcut { mods, key })
}

/// Parses multiline binding text where each non-empty line is one alternative shortcut binding.
///
/// Deduplicates case-insensitively while preserving user line order. Returns line-numbered Chinese
/// error messages on invalid entries.
pub fn parse_binding_lines(text: &str) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = parse_gesture(trimmed)
            .map(|g| g.normalized)
            .map_err(|err| format!("第 {} 行：{err}", idx + 1))?;
        if !result
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&normalized))
        {
            result.push(normalized);
        }
    }
    Ok(result)
}

/// Replaces bindings for `editor_platform` while preserving all other platforms' bindings.
///
/// Mirrors `ShortcutCenterViewModel.SaveAsync`: `"all"` entries are expanded to the three desktop
/// platforms before dropping `editor_platform`, so removing a key on Windows never removes it on
/// macOS or Linux.
pub fn replace_platform_bindings(
    existing: &[ShortcutBinding],
    editor_platform: &str,
    new_gestures: &[String],
) -> Vec<ShortcutBinding> {
    let mut merged: Vec<ShortcutBinding> = Vec::new();
    let push_unique = |list: &mut Vec<ShortcutBinding>, binding: ShortcutBinding| {
        if !list.iter().any(|b| {
            b.platform.eq_ignore_ascii_case(&binding.platform)
                && b.gesture.eq_ignore_ascii_case(&binding.gesture)
        }) {
            list.push(binding);
        }
    };

    for binding in existing {
        if binding.platform.eq_ignore_ascii_case("all") {
            for target in PLATFORMS {
                if !target.eq_ignore_ascii_case(editor_platform) {
                    push_unique(
                        &mut merged,
                        ShortcutBinding {
                            gesture: binding.gesture.clone(),
                            platform: target.to_owned(),
                        },
                    );
                }
            }
        } else if !binding.platform.eq_ignore_ascii_case(editor_platform) {
            push_unique(&mut merged, binding.clone());
        }
    }

    for gesture in new_gestures {
        push_unique(
            &mut merged,
            ShortcutBinding {
                gesture: gesture.clone(),
                platform: editor_platform.to_ascii_lowercase(),
            },
        );
    }

    merged
}

/// Returns whether two shortcut definitions share an overlapping dispatch scope and context.
///
/// Mirrors `ShortcutCatalog.Overlaps`:
/// - Different scopes do not overlap (tool outranks application; system belongs to Runner).
/// - Different tools do not overlap.
/// - Within the same scope/tool, an empty context overlaps every context; otherwise exact match.
pub fn scopes_overlap(
    left_scope: &str,
    left_tool: &str,
    left_context: &str,
    right_scope: &str,
    right_tool: &str,
    right_context: &str,
) -> bool {
    if !left_scope.eq_ignore_ascii_case(right_scope) {
        return false;
    }
    if left_scope.eq_ignore_ascii_case("tool") && !left_tool.eq_ignore_ascii_case(right_tool) {
        return false;
    }
    left_context.is_empty() || right_context.is_empty() || left_context == right_context
}

/// Builds a schema-v1 bindings-only JSON export string (no command arguments or credentials).
pub fn export_overrides_json(overrides: &[(String, Vec<ShortcutBinding>, bool)]) -> String {
    let items: Vec<Value> = overrides
        .iter()
        .map(|(id, bindings, disabled)| {
            json!({
                "id": id,
                "bindings": bindings.iter().map(ShortcutBinding::to_json).collect::<Vec<_>>(),
                "disabled": disabled,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "schemaVersion": 1,
        "overrides": items,
    }))
    .unwrap_or_else(|_| "{\"schemaVersion\":1,\"overrides\":[]}".to_owned())
}

/// Validates a schema-v1 shortcut export JSON document and converts it into `ShortcutEdit` JSON
/// payloads ready for `("shortcuts.apply", {"revision": n, "edits": [...]})`.
pub fn parse_import_edits(json_text: &str) -> Result<Vec<Value>, String> {
    let doc: Value = serde_json::from_str(json_text.trim())
        .map_err(|err| format!("JSON 解析失败：{err}"))?;
    let obj = doc
        .as_object()
        .ok_or_else(|| "导入内容必须是 JSON 对象（schemaVersion: 1）。".to_owned())?;

    let version = obj
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .ok_or_else(|| "缺少有效的 schemaVersion 字段（仅支持版本 1）。".to_owned())?;
    if version != 1 {
        return Err(format!("不支持的 schemaVersion：{version}（仅支持版本 1）。"));
    }

    let overrides = obj
        .get("overrides")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少 overrides 数组字段。".to_owned())?;

    let mut seen_ids: Vec<String> = Vec::with_capacity(overrides.len());
    let mut edits = Vec::with_capacity(overrides.len());

    for (idx, item) in overrides.iter().enumerate() {
        let entry = item
            .as_object()
            .ok_or_else(|| format!("第 {} 项覆盖记录不是对象。", idx + 1))?;
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("第 {} 项缺少有效的操作 ID。", idx + 1))?;
        let id_lower = id.to_ascii_lowercase();
        if seen_ids.contains(&id_lower) {
            return Err(format!("导入文件中存在重复的操作 ID：{id}"));
        }
        seen_ids.push(id_lower);

        let raw_bindings = entry
            .get("bindings")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("操作“{id}”缺少 bindings 数组。"))?;
        let mut normalized_bindings: Vec<ShortcutBinding> = Vec::with_capacity(raw_bindings.len());
        for (bi, binding_val) in raw_bindings.iter().enumerate() {
            let bobj = binding_val
                .as_object()
                .ok_or_else(|| format!("操作“{id}”的第 {} 条绑定不是对象。", bi + 1))?;
            let raw_gesture = bobj
                .get("gesture")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("操作“{id}”的第 {} 条绑定缺少 gesture 字符串。", bi + 1))?;
            let gesture = normalize_gesture(raw_gesture)
                .map_err(|err| format!("操作“{id}”的第 {} 条绑定无效：{err}", bi + 1))?;
            let platform = match bobj.get("platform").and_then(Value::as_str) {
                Some(p) => normalize_platform(p)
                    .map_err(|err| format!("操作“{id}”的第 {} 条绑定无效：{err}", bi + 1))?,
                None => "all".to_owned(),
            };
            let candidate = ShortcutBinding { gesture, platform };
            if !normalized_bindings.iter().any(|b| {
                b.platform.eq_ignore_ascii_case(&candidate.platform)
                    && b.gesture.eq_ignore_ascii_case(&candidate.gesture)
            }) {
                normalized_bindings.push(candidate);
            }
        }

        let disabled = match entry.get("disabled") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => return Err(format!("操作“{id}”的 disabled 字段必须是布尔值。")),
        };

        edits.push(json!({
            "id": id,
            "bindings": normalized_bindings.iter().map(ShortcutBinding::to_json).collect::<Vec<_>>(),
            "disabled": disabled,
            "reset": false,
        }));
    }

    Ok(edits)
}

fn parse_modifier(token: &str) -> Option<u32> {
    match token.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(MOD_CONTROL),
        "alt" | "option" | "opt" => Some(MOD_ALT),
        "shift" => Some(MOD_SHIFT),
        "win" | "windows" | "meta" | "cmd" | "command" | "super" => Some(MOD_WIN),
        _ => None,
    }
}

fn format_normalized(modifiers: u32, key: &str) -> String {
    let mut parts = Vec::with_capacity(5);
    if modifiers & MOD_CONTROL != 0 {
        parts.push("Ctrl");
    }
    if modifiers & MOD_ALT != 0 {
        parts.push("Alt");
    }
    if modifiers & MOD_SHIFT != 0 {
        parts.push("Shift");
    }
    if modifiers & MOD_WIN != 0 {
        parts.push("Win");
    }
    parts.push(key);
    parts.join("+")
}

fn normalize_key_token(token: &str) -> Result<String, String> {
    let trimmed = token.trim();
    if trimmed.len() == 1 {
        let ch = trimmed.chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            return Ok(ch.to_ascii_uppercase().to_string());
        }
        if ch.is_ascii_digit() {
            return Ok(ch.to_string());
        }
        if let Some(oem) = punctuation_to_oem(ch) {
            return Ok(oem.to_owned());
        }
    }

    if let Some(rest) = trimmed
        .strip_prefix('F')
        .or_else(|| trimmed.strip_prefix('f'))
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(num) = rest.parse::<u8>()
        && (1..=24).contains(&num)
    {
        return Ok(format!("F{num}"));
    }

    let canonical = match trimmed.to_ascii_lowercase().as_str() {
        "space" => "Space",
        "tab" => "Tab",
        "enter" | "return" => "Enter",
        "escape" | "esc" => "Escape",
        "backspace" => "Backspace",
        "delete" | "del" => "Delete",
        "insert" | "ins" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "pgup" => "PageUp",
        "pagedown" | "pgdn" => "PageDown",
        "left" => "Left",
        "up" => "Up",
        "right" => "Right",
        "down" => "Down",
        "oemcomma" => "OemComma",
        "oemperiod" => "OemPeriod",
        "oemminus" => "OemMinus",
        "oemplus" => "OemPlus",
        "oemopenbrackets" => "OemOpenBrackets",
        "oemclosebrackets" => "OemCloseBrackets",
        "oemsemicolon" => "OemSemicolon",
        "oemquotes" => "OemQuotes",
        "oemquestion" => "OemQuestion",
        "oempipe" => "OemPipe",
        "oemtilde" => "OemTilde",
        _ => return Err(format!("不支持的按键名称：“{trimmed}”")),
    };
    Ok(canonical.to_owned())
}

fn punctuation_to_oem(ch: char) -> Option<&'static str> {
    match ch {
        ',' => Some("OemComma"),
        '.' => Some("OemPeriod"),
        '-' => Some("OemMinus"),
        '=' | '+' => Some("OemPlus"),
        '[' => Some("OemOpenBrackets"),
        ']' => Some("OemCloseBrackets"),
        ';' => Some("OemSemicolon"),
        '\'' => Some("OemQuotes"),
        '/' => Some("OemQuestion"),
        '\\' => Some("OemPipe"),
        '`' => Some("OemTilde"),
        _ => None,
    }
}

fn oem_to_punctuation(name: &str) -> Option<char> {
    match name {
        "OemComma" => Some(','),
        "OemPeriod" => Some('.'),
        "OemMinus" => Some('-'),
        "OemPlus" => Some('='),
        "OemOpenBrackets" => Some('['),
        "OemCloseBrackets" => Some(']'),
        "OemSemicolon" => Some(';'),
        "OemQuotes" => Some('\''),
        "OemQuestion" => Some('/'),
        "OemPipe" => Some('\\'),
        "OemTilde" => Some('`'),
        _ => None,
    }
}

fn name_to_cpui_key(name: &str) -> Option<Key> {
    match name {
        "Backspace" => Some(Key::Backspace),
        "Delete" => Some(Key::Delete),
        "Insert" => Some(Key::Insert),
        "Left" => Some(Key::Left),
        "Right" => Some(Key::Right),
        "Up" => Some(Key::Up),
        "Down" => Some(Key::Down),
        "Home" => Some(Key::Home),
        "End" => Some(Key::End),
        "Enter" => Some(Key::Enter),
        "Tab" => Some(Key::Tab),
        "Space" => Some(Key::Space),
        "Escape" => Some(Key::Escape),
        "PageUp" => Some(Key::PageUp),
        "PageDown" => Some(Key::PageDown),
        "F1" => Some(Key::F1),
        "F2" => Some(Key::F2),
        "F3" => Some(Key::F3),
        "F4" => Some(Key::F4),
        "F5" => Some(Key::F5),
        "F6" => Some(Key::F6),
        "F7" => Some(Key::F7),
        "F8" => Some(Key::F8),
        "F9" => Some(Key::F9),
        "F10" => Some(Key::F10),
        "F11" => Some(Key::F11),
        "F12" => Some(Key::F12),
        _ => None,
    }
}

fn cpui_key_name(key: Key) -> Option<&'static str> {
    match key {
        Key::Backspace => Some("Backspace"),
        Key::Delete => Some("Delete"),
        Key::Insert => Some("Insert"),
        Key::Left => Some("Left"),
        Key::Right => Some("Right"),
        Key::Up => Some("Up"),
        Key::Down => Some("Down"),
        Key::Home => Some("Home"),
        Key::End => Some("End"),
        Key::Enter => Some("Enter"),
        Key::Tab => Some("Tab"),
        Key::Space => Some("Space"),
        Key::Escape => Some("Escape"),
        Key::PageUp => Some("PageUp"),
        Key::PageDown => Some("PageDown"),
        Key::F1 => Some("F1"),
        Key::F2 => Some("F2"),
        Key::F3 => Some("F3"),
        Key::F4 => Some("F4"),
        Key::F5 => Some("F5"),
        Key::F6 => Some("F6"),
        Key::F7 => Some("F7"),
        Key::F8 => Some("F8"),
        Key::F9 => Some("F9"),
        Key::F10 => Some("F10"),
        Key::F11 => Some("F11"),
        Key::F12 => Some("F12"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_modifiers_and_display() {
        assert_eq!(normalize_gesture("shift+cmd+k").unwrap(), "Shift+Win+K");
        assert_eq!(normalize_gesture("control+alt+esc").unwrap(), "Ctrl+Alt+Escape");
        assert_eq!(normalize_gesture("pgdn").unwrap(), "PageDown");
        assert_eq!(normalize_gesture("f12").unwrap(), "F12");
        assert_eq!(normalize_gesture("Ctrl+,").unwrap(), "Ctrl+OemComma");
        assert_eq!(display_gesture("Shift+Win+K", "macos"), "Shift+Cmd+K");
        assert_eq!(display_gesture("Shift+Win+K", "windows"), "Shift+Win+K");
        assert!(normalize_gesture("Ctrl+A+B").is_err());
        assert!(normalize_gesture("Ctrl+").is_err());
        assert!(normalize_gesture("").is_err());
    }

    #[test]
    fn expands_all_platform_bindings_without_losing_other_platforms() {
        let existing = vec![ShortcutBinding {
            gesture: "F5".to_owned(),
            platform: "all".to_owned(),
        }];
        let updated = replace_platform_bindings(&existing, "windows", &["Ctrl+R".to_owned()]);
        assert!(updated.contains(&ShortcutBinding {
            gesture: "F5".to_owned(),
            platform: "macos".to_owned(),
        }));
        assert!(updated.contains(&ShortcutBinding {
            gesture: "F5".to_owned(),
            platform: "linux".to_owned(),
        }));
        assert!(updated.contains(&ShortcutBinding {
            gesture: "Ctrl+R".to_owned(),
            platform: "windows".to_owned(),
        }));
        assert!(!updated.contains(&ShortcutBinding {
            gesture: "F5".to_owned(),
            platform: "windows".to_owned(),
        }));
    }

    #[test]
    fn scope_overlap_matches_shortcut_catalog_rules() {
        assert!(!scopes_overlap("system", "", "", "application", "", ""));
        assert!(!scopes_overlap("tool", "a", "", "application", "", ""));
        assert!(!scopes_overlap("tool", "a", "", "tool", "b", ""));
        assert!(!scopes_overlap("tool", "a", "logs", "tool", "a", "settings"));
        assert!(scopes_overlap("tool", "a", "", "tool", "a", "logs"));
        assert!(scopes_overlap("application", "", "", "application", "", ""));
    }

    #[test]
    fn parses_multiline_bindings_and_rejects_bad_line() {
        let lines = parse_binding_lines("ctrl+k\n\nShift+Cmd+P\nCTRL+K\n").unwrap();
        assert_eq!(lines, vec!["Ctrl+K", "Shift+Win+P"]);
        let err = parse_binding_lines("Ctrl+K\nInvalidKey").unwrap_err();
        assert!(err.contains("第 2 行"));
    }

    #[test]
    fn validates_schema_v1_export_and_import() {
        let json = export_overrides_json(&[(
            "shell.refresh".to_owned(),
            vec![ShortcutBinding {
                gesture: "Cmd+R".to_owned(),
                platform: "macos".to_owned(),
            }],
            false,
        )]);
        let edits = parse_import_edits(&json).unwrap();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0]["id"], "shell.refresh");
        assert_eq!(edits[0]["bindings"][0]["gesture"], "Win+R");
        assert_eq!(edits[0]["bindings"][0]["platform"], "macos");
        assert_eq!(edits[0]["reset"], false);

        assert!(parse_import_edits(r#"{"schemaVersion":2,"overrides":[]}"#).is_err());
        assert!(
            parse_import_edits(
                r#"{"schemaVersion":1,"overrides":[{"id":"a","bindings":[]},{"id":"A","bindings":[]}]}"#
            )
            .is_err()
        );
        assert!(
            parse_import_edits(
                r#"{"schemaVersion":1,"overrides":[{"id":"a","bindings":[{"gesture":"Ctrl+K","platform":"bsd"}]}]}"#
            )
            .is_err()
        );
        assert!(
            parse_import_edits(
                r#"{"schemaVersion":1,"overrides":[{"id":"a","bindings":[],"disabled":"yes"}]}"#
            )
            .is_err()
        );
    }

    #[test]
    fn converts_cpui_shortcut_and_key() {
        let sc = Shortcut::new('k').ctrl().shift();
        assert_eq!(from_cpui_shortcut(sc).as_deref(), Some("Ctrl+Shift+K"));
        assert_eq!(to_cpui_shortcut("Ctrl+Shift+K"), Some(sc));
        assert_eq!(
            to_cpui_shortcut("Alt+PageUp"),
            Some(Shortcut::new(Key::PageUp).alt())
        );
        assert_eq!(
            to_cpui_shortcut("Ctrl+Esc"),
            Some(Shortcut::new(Key::Escape).ctrl())
        );
        assert_eq!(
            from_cpui_shortcut(to_cpui_shortcut("Ctrl++").unwrap()).as_deref(),
            Some("Ctrl+OemPlus")
        );
        assert_eq!(to_cpui_shortcut("Ctrl+F13"), None);
        assert_eq!(
            from_cpui_key(Key::Escape, false, false, false, false).as_deref(),
            Some("Escape")
        );
        assert_eq!(from_cpui_shortcut(Shortcut::new(Key::Copy)), None);
    }
}
