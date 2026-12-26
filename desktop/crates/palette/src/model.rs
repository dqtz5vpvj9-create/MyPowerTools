//! Defensive snapshot models and command parameter draft/validation logic.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use cpui::Shortcut;
use serde_json::{Map, Value, json};

use crate::gesture::{
    ShortcutBinding, current_platform, display_gesture, normalize_gesture, normalize_platform,
    scopes_overlap, to_cpui_shortcut,
};

/// Active page route selected by `snapshot["_route"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Route {
    #[default]
    Palette,
    Shortcuts,
}

impl Route {
    pub fn from_snapshot(value: &Value) -> Self {
        match value.get("_route").and_then(Value::as_str) {
            Some("shortcuts") => Self::Shortcuts,
            _ => Self::Palette,
        }
    }
}

/// Parsed snapshot passed by the host shell to [`crate::Page::show`].
#[derive(Debug, Clone)]
pub struct SnapshotData {
    pub route: Route,
    pub busy: bool,
    pub error: String,
    pub platform: String,
    pub revision: u64,
    pub system_status: String,
    pub commands: Vec<CommandSpec>,
    pub tools: Vec<ToolSpec>,
    pub shortcuts: Vec<ShortcutSpec>,
    pub registrations: Vec<RegistrationSpec>,
    pub recent: Vec<String>,
}

/// A command entry from `snapshot.commands`.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub module: String,
    pub tool_id: String,
    pub route: String,
    pub kind: String,
    pub execution: String,
    pub parameters: Vec<ParamSpec>,
    pub danger: bool,
    pub danger_reason: String,
    pub requires_elevation: bool,
    pub disabled: bool,
    pub disabled_reason: String,
}

impl CommandSpec {
    pub fn is_navigation(&self) -> bool {
        self.kind.eq_ignore_ascii_case("navigation")
    }

    pub fn is_dynamic(&self) -> bool {
        let kind = self.kind.to_ascii_lowercase();
        let execution = self.execution.to_ascii_lowercase();
        kind.contains("dynamic") || execution.contains("dynamic")
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub fn requires_dry_run(&self) -> bool {
        let lower = self.execution.to_ascii_lowercase();
        lower.contains("dry") || lower.contains("preview")
    }

    pub fn requires_confirmation(&self) -> bool {
        let lower = self.execution.to_ascii_lowercase();
        self.danger
            || self.requires_elevation
            || !self.danger_reason.is_empty()
            || lower.contains("confirm")
            || lower.contains("danger")
            || lower.contains("elevat")
            || lower.contains("broker")
    }

    /// Concise plain-Chinese execution mode label for non-technical users.
    pub fn plain_mode_label(&self) -> &'static str {
        let lower = self.execution.to_ascii_lowercase();
        if self.is_dynamic() {
            "动态操作（先核对预览）"
        } else if self.requires_dry_run() {
            "先预览再确认"
        } else if self.requires_elevation || lower.contains("broker") || lower.contains("elevat") {
            "受控变更（需先确认）"
        } else if self.danger || lower.contains("confirm") || lower.contains("danger") {
            "执行前需确认"
        } else if lower.is_empty() || lower == "direct" || lower == "open" {
            if self.is_navigation() {
                "直接打开"
            } else {
                "标准操作"
            }
        } else if lower.contains("http") || lower.contains("runtime") {
            "工具操作"
        } else {
            "按预览参数执行"
        }
    }

    /// Plain-Chinese preview explaining what this action will do and the next step.
    pub fn plain_action_preview(&self) -> String {
        let target = non_empty_or(self.title.clone(), &self.id);
        if self.is_disabled() {
            let reason = plain_reason_text(&self.disabled_reason);
            if reason.is_empty() {
                return format!(
                    "“{target}”当前暂不可用。下一步：返回列表选择其他可用操作，或前往对应工具页面查看状态。"
                );
            }
            return format!(
                "“{target}”当前暂不可用：{reason}。下一步：返回列表选择其他可用操作，或前往对应工具页面查看状态。"
            );
        }
        if self.is_navigation() && !self.requires_confirmation() && !self.requires_dry_run() {
            return format!(
                "将在当前窗口打开“{target}”页面，不会修改系统设置。点击“打开”即可前往。"
            );
        }
        if self.requires_elevation || self.execution.to_ascii_lowercase().contains("broker") {
            return format!(
                "将按上方参数预览对“{target}”执行受控变更。请先核对目标与参数，勾选下方确认项后才会提交；如需改用常规方式，可返回对应工具页面查看。"
            );
        }
        if self.danger {
            return format!(
                "将按上方参数预览执行“{target}”，此操作可能修改或删除重要数据。请先核对目标与参数，确认无误后再勾选下方确认项。"
            );
        }
        if self.requires_dry_run() {
            return format!(
                "将先预演检查“{target}”的参数。请点击“校验参数”并核对预览内容，确认无误后即可执行。"
            );
        }
        if self.is_dynamic() {
            return format!(
                "“{target}”为当前工具提供的动态操作。请核对上方目标与参数预览，确认无误后再点击执行。"
            );
        }
        if !self.parameters.is_empty() {
            return format!(
                "将按上方参数预览执行“{target}”（共 {} 项参数）。确认参数无误后点击“确认执行”。",
                self.parameters.len()
            );
        }
        format!("将执行“{target}”（无额外参数），不会更改其他工具配置。点击“确认执行”即可开始。")
    }

    /// Plain-Chinese confirmation prompt that keeps the real consent barrier without internal jargon.
    pub fn plain_confirmation_text(&self) -> String {
        let target = non_empty_or(self.title.clone(), &self.id);
        if !self.danger_reason.is_empty() {
            let reason = plain_danger_reason(&self.danger_reason);
            format!(
                "“{target}”执行前需要您确认（{reason}）。请先核对上方操作预览与参数，确认无误后再勾选下方确认项。"
            )
        } else if self.requires_elevation || self.execution.to_ascii_lowercase().contains("broker")
        {
            format!(
                "“{target}”涉及受控变更，执行前需要您明确确认。请先核对上方操作预览与参数，确认无误后再勾选下方确认项；如需改用常规方式，可返回对应工具页面查看。"
            )
        } else {
            format!(
                "“{target}”可能修改或删除重要数据，执行前需要您明确确认。请先核对上方操作预览与参数，确认无误后再勾选下方确认项。"
            )
        }
    }

    pub fn target_tool_id(&self) -> &str {
        if !self.tool_id.is_empty() {
            &self.tool_id
        } else if !self.module.is_empty() {
            &self.module
        } else {
            &self.id
        }
    }
}

/// A typed command parameter from `command.parameters`.
#[derive(Debug, Clone)]
pub struct ParamSpec {
    pub id: String,
    pub label: String,
    pub param_type: String,
    pub required: bool,
    pub default_value: String,
    pub default_bool: bool,
}

impl ParamSpec {
    pub fn is_boolean(&self) -> bool {
        matches!(
            self.param_type.to_ascii_lowercase().as_str(),
            "bool" | "boolean" | "toggle"
        )
    }

    pub fn is_integer(&self) -> bool {
        matches!(
            self.param_type.to_ascii_lowercase().as_str(),
            "integer" | "int"
        )
    }

    pub fn is_number(&self) -> bool {
        matches!(
            self.param_type.to_ascii_lowercase().as_str(),
            "number" | "float" | "double"
        )
    }

    pub fn is_password(&self) -> bool {
        self.param_type.eq_ignore_ascii_case("password")
    }
}

/// A tool navigation entry from `snapshot.tools`.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub id: String,
    pub title: String,
    pub description: String,
    pub route: String,
    pub disabled: bool,
    pub disabled_reason: String,
}

/// A shortcut entry from `snapshot.shortcuts`.
#[derive(Debug, Clone)]
pub struct ShortcutSpec {
    pub id: String,
    pub command_id: String,
    pub title: String,
    pub owner: String,
    pub scope: String,
    pub tool_id: String,
    pub context: String,
    pub description: String,
    pub bindings: Vec<ShortcutBinding>,
    pub default_bindings: Vec<ShortcutBinding>,
    pub is_user: bool,
    pub disabled: bool,
    pub enabled_by_default: bool,
    pub available: bool,
    pub allow_in_text_input: bool,
}

impl ShortcutSpec {
    pub fn effective_disabled(&self) -> bool {
        if self.is_user {
            self.disabled
        } else {
            self.disabled || !self.enabled_by_default
        }
    }

    pub fn scope_label(&self) -> String {
        match self.scope.to_ascii_lowercase().as_str() {
            "system" => "系统 · 后台全局".to_owned(),
            "tool" if self.context.is_empty() => "工具 · 当前工作区".to_owned(),
            "tool" => format!("工具 · {}", self.context),
            _ => "应用 · 窗口聚焦".to_owned(),
        }
    }

    /// Returns deduplicated normalized bindings applicable on `platform`.
    pub fn bindings_for_platform(&self, platform: &str) -> Vec<String> {
        let mut out = Vec::new();
        for b in &self.bindings {
            if !b.platform.eq_ignore_ascii_case("all") && !b.platform.eq_ignore_ascii_case(platform)
            {
                continue;
            }
            if let Ok(norm) = normalize_gesture(&b.gesture)
                && !out.iter().any(|g: &String| g.eq_ignore_ascii_case(&norm))
            {
                out.push(norm);
            }
        }
        out
    }

    /// Returns the display string for effective bindings on `platform`.
    pub fn display_bindings(&self, platform: &str) -> String {
        let list = self.bindings_for_platform(platform);
        if list.is_empty() {
            "未绑定".to_owned()
        } else {
            list.into_iter()
                .map(|g| display_gesture(&g, platform))
                .collect::<Vec<_>>()
                .join(" / ")
        }
    }
}

/// Optional native registration feedback from `snapshot.registrations`.
#[derive(Debug, Clone)]
pub struct RegistrationSpec {
    pub shortcut_id: String,
    pub requested_gesture: String,
    pub actual_gesture: String,
    pub state: String,
    pub message: String,
}

/// Computed view row for the shortcut configuration center, including conflict detection.
#[derive(Debug, Clone)]
pub struct ShortcutRow {
    pub spec: ShortcutSpec,
    pub effective_gestures: Vec<String>,
    pub bindings_display: String,
    pub source_label: &'static str,
    pub state_label: String,
    pub conflicts: Vec<String>,
    pub overridden_by: Option<String>,
    pub overrides: Vec<String>,
    pub invalid_bindings: Vec<String>,
    pub registration_notes: Vec<String>,
    pub is_conflict: bool,
    pub is_modified: bool,
    pub is_unbound: bool,
    pub unregister_failed: bool,
}

/// Precedence breakdown when previewing candidate gestures in the shortcut editor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictPreview {
    pub overridden_by: Option<String>,
    pub overrides: Vec<String>,
}

/// Parses a `serde_json::Value` snapshot without panicking or fabricating mock entries.
pub fn parse_snapshot(value: &Value) -> SnapshotData {
    let route = Route::from_snapshot(value);
    let busy = value
        .get("_busy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error = get_string(value, "_error");
    let platform = {
        let raw = get_string(value, "platform");
        if raw.is_empty() {
            current_platform().to_owned()
        } else {
            normalize_platform(&raw).unwrap_or_else(|_| current_platform().to_owned())
        }
    };
    let revision = value.get("revision").and_then(Value::as_u64).unwrap_or(0);
    let system_status = get_string(value, "systemStatus");

    let commands = value
        .get("commands")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_command).collect())
        .unwrap_or_default();

    let tools = value
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_tool).collect())
        .unwrap_or_default();

    let shortcuts = value
        .get("shortcuts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_shortcut).collect())
        .unwrap_or_default();

    let registrations = value
        .get("registrations")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_registration).collect())
        .unwrap_or_default();

    let recent = parse_recent(value);

    SnapshotData {
        route,
        busy,
        error,
        platform,
        revision,
        system_status,
        commands,
        tools,
        shortcuts,
        registrations,
        recent,
    }
}

/// Computes shortcut rows with scope-aware conflict detection, precedence winner/loser tracking,
/// invalid binding reporting, and native registration status.
pub fn build_shortcut_rows(data: &SnapshotData) -> Vec<ShortcutRow> {
    let platform = &data.platform;

    let mut title_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in &data.shortcuts {
        *title_counts.entry(s.title.clone()).or_insert(0) += 1;
    }
    let display_name = |s: &ShortcutSpec| -> String {
        if title_counts.get(&s.title).copied().unwrap_or(0) > 1 {
            format!("{} ({})", s.title, s.id)
        } else {
            s.title.clone()
        }
    };

    // Collect effective active entries once for conflict comparison.
    let effective: Vec<(&ShortcutSpec, Vec<String>)> = data
        .shortcuts
        .iter()
        .filter(|s| s.available && !s.effective_disabled())
        .map(|s| (s, s.bindings_for_platform(platform)))
        .collect();

    let mut rows = Vec::with_capacity(data.shortcuts.len());
    for spec in &data.shortcuts {
        let disabled = spec.effective_disabled();
        let active_gestures = if spec.available && !disabled {
            spec.bindings_for_platform(platform)
        } else {
            Vec::new()
        };
        let configured_gestures = spec.bindings_for_platform(platform);
        let invalid_bindings: Vec<String> = spec
            .bindings
            .iter()
            .filter(|b| {
                b.platform.eq_ignore_ascii_case("all") || b.platform.eq_ignore_ascii_case(platform)
            })
            .filter(|b| normalize_gesture(&b.gesture).is_err())
            .map(|b| b.gesture.clone())
            .collect();
        let is_unbound = configured_gestures.is_empty();
        let is_modified = spec.is_user;

        let spec_priority = (spec.is_user, Reverse(spec.id.to_ascii_lowercase()));
        let mut seen_conflict_ids: Vec<String> = Vec::new();
        let mut conflicts = Vec::new();
        let mut overrides = Vec::new();
        let mut highest_winner: Option<((bool, Reverse<String>), String)> = None;

        if spec.available && !disabled {
            for gesture in &active_gestures {
                for (other, other_gestures) in &effective {
                    if other.id.eq_ignore_ascii_case(&spec.id) {
                        continue;
                    }
                    if !scopes_overlap(
                        &spec.scope,
                        &spec.tool_id,
                        &spec.context,
                        &other.scope,
                        &other.tool_id,
                        &other.context,
                    ) {
                        continue;
                    }
                    if !other_gestures
                        .iter()
                        .any(|og| og.eq_ignore_ascii_case(gesture))
                    {
                        continue;
                    }
                    let label = display_name(other);
                    let other_id_lower = other.id.to_ascii_lowercase();
                    if !seen_conflict_ids.contains(&other_id_lower) {
                        seen_conflict_ids.push(other_id_lower);
                        conflicts.push(label.clone());
                    }
                    let other_priority = (other.is_user, Reverse(other.id.to_ascii_lowercase()));
                    if other_priority > spec_priority {
                        if highest_winner
                            .as_ref()
                            .is_none_or(|(best, _)| other_priority > *best)
                        {
                            highest_winner = Some((other_priority, label));
                        }
                    } else if !overrides.iter().any(|name: &String| name == &label) {
                        overrides.push(label);
                    }
                }
            }
        }
        let overridden_by = highest_winner.map(|(_, name)| name);

        let regs: Vec<&RegistrationSpec> = data
            .registrations
            .iter()
            .filter(|r| r.shortcut_id.eq_ignore_ascii_case(&spec.id))
            .collect();
        let unregister_failed = regs
            .iter()
            .any(|r| r.state.eq_ignore_ascii_case("unregister-failed"));
        let reg_conflict = regs
            .iter()
            .any(|r| r.state.eq_ignore_ascii_case("conflict"));

        let registration_notes: Vec<String> = regs
            .iter()
            .map(|r| {
                let msg = plain_reason_text(&r.message);
                if r.actual_gesture.is_empty() {
                    format!("{}: {}", r.requested_gesture, msg)
                } else {
                    format!(
                        "{}: {}（实际生效：{}）",
                        r.requested_gesture, msg, r.actual_gesture
                    )
                }
            })
            .collect();

        let state_label = if unregister_failed {
            "注销失败 · 旧快捷键可能仍生效".to_owned()
        } else if !spec.available {
            "暂不可用 · 可重绑或清理".to_owned()
        } else if disabled {
            "已禁用".to_owned()
        } else if !invalid_bindings.is_empty() && configured_gestures.is_empty() {
            "绑定无效 · 请修正".to_owned()
        } else if is_unbound {
            "未绑定".to_owned()
        } else if reg_conflict {
            "系统注册冲突".to_owned()
        } else if let Some(winner) = &overridden_by {
            format!("已被“{winner}”覆盖")
        } else if !overrides.is_empty() {
            "冲突 · 当前优先覆盖".to_owned()
        } else if spec.scope.eq_ignore_ascii_case("system") {
            let states: Vec<&str> = regs.iter().map(|r| r.state.as_str()).collect();
            if states.is_empty() {
                "系统级 · 等待注册".to_owned()
            } else {
                states.join(" / ")
            }
        } else {
            "生效中".to_owned()
        };

        rows.push(ShortcutRow {
            bindings_display: spec.display_bindings(platform),
            effective_gestures: configured_gestures,
            source_label: if is_modified { "用户覆盖" } else { "默认" },
            state_label,
            is_conflict: !conflicts.is_empty() || reg_conflict || unregister_failed,
            conflicts,
            overridden_by,
            overrides,
            invalid_bindings,
            registration_notes,
            is_modified,
            is_unbound,
            unregister_failed,
            spec: spec.clone(),
        });
    }

    rows.sort_by(|a, b| {
        a.spec
            .owner
            .to_ascii_lowercase()
            .cmp(&b.spec.owner.to_ascii_lowercase())
            .then_with(|| {
                a.spec
                    .title
                    .to_ascii_lowercase()
                    .cmp(&b.spec.title.to_ascii_lowercase())
            })
            .then_with(|| {
                a.spec
                    .id
                    .to_ascii_lowercase()
                    .cmp(&b.spec.id.to_ascii_lowercase())
            })
    });
    rows
}

/// Computes overlapping action titles when previewing candidate gestures on `editor_platform`.
pub fn preview_conflicts(
    shortcuts: &[ShortcutSpec],
    selected: &ShortcutSpec,
    editor_platform: &str,
    candidate_gestures: &[String],
) -> Vec<String> {
    let mut title_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in shortcuts {
        *title_counts.entry(s.title.clone()).or_insert(0) += 1;
    }
    let mut seen_ids: Vec<String> = Vec::new();
    let mut hits = Vec::new();
    for other in shortcuts {
        if other.id.eq_ignore_ascii_case(&selected.id)
            || !other.available
            || other.effective_disabled()
        {
            continue;
        }
        if !scopes_overlap(
            &selected.scope,
            &selected.tool_id,
            &selected.context,
            &other.scope,
            &other.tool_id,
            &other.context,
        ) {
            continue;
        }
        let other_gestures = other.bindings_for_platform(editor_platform);
        let other_id_lower = other.id.to_ascii_lowercase();
        if candidate_gestures.iter().any(|cand| {
            other_gestures
                .iter()
                .any(|og| og.eq_ignore_ascii_case(cand))
        }) && !seen_ids.contains(&other_id_lower)
        {
            seen_ids.push(other_id_lower);
            let label = if title_counts.get(&other.title).copied().unwrap_or(0) > 1 {
                format!("{} ({})", other.title, other.id)
            } else {
                other.title.clone()
            };
            hits.push(label);
        }
    }
    hits
}

/// Computes which overlapping actions the saved draft (as a user override) would outrank or lose
/// to under `docs/SHORTCUT_CENTER.md` precedence rules.
pub fn preview_conflict_resolution(
    shortcuts: &[ShortcutSpec],
    selected: &ShortcutSpec,
    editor_platform: &str,
    candidate_gestures: &[String],
) -> ConflictPreview {
    let mut title_counts: BTreeMap<String, usize> = BTreeMap::new();
    for s in shortcuts {
        *title_counts.entry(s.title.clone()).or_insert(0) += 1;
    }
    let selected_priority = (true, Reverse(selected.id.to_ascii_lowercase()));
    let mut highest_winner: Option<((bool, Reverse<String>), String)> = None;
    let mut overrides = Vec::new();
    let mut seen_override_ids: Vec<String> = Vec::new();

    for other in shortcuts {
        if other.id.eq_ignore_ascii_case(&selected.id)
            || !other.available
            || other.effective_disabled()
        {
            continue;
        }
        if !scopes_overlap(
            &selected.scope,
            &selected.tool_id,
            &selected.context,
            &other.scope,
            &other.tool_id,
            &other.context,
        ) {
            continue;
        }
        let other_gestures = other.bindings_for_platform(editor_platform);
        if !candidate_gestures.iter().any(|cand| {
            other_gestures
                .iter()
                .any(|og| og.eq_ignore_ascii_case(cand))
        }) {
            continue;
        }
        let label = if title_counts.get(&other.title).copied().unwrap_or(0) > 1 {
            format!("{} ({})", other.title, other.id)
        } else {
            other.title.clone()
        };
        let other_priority = (other.is_user, Reverse(other.id.to_ascii_lowercase()));
        if other_priority > selected_priority {
            if highest_winner
                .as_ref()
                .is_none_or(|(best, _)| other_priority > *best)
            {
                highest_winner = Some((other_priority, label));
            }
        } else {
            let lower = other.id.to_ascii_lowercase();
            if !seen_override_ids.contains(&lower) {
                seen_override_ids.push(lower);
                overrides.push(label);
            }
        }
    }

    ConflictPreview {
        overridden_by: highest_winner.map(|(_, name)| name),
        overrides,
    }
}

/// Resolves the winning non-system shortcut for `gesture`, matching `ShortcutCatalog.Resolve`.
pub fn resolve_effective_shortcut<'a>(
    data: &'a SnapshotData,
    gesture: &str,
    tool_id: &str,
    context: &str,
    text_input: bool,
    overlay_open: bool,
) -> Option<&'a ShortcutSpec> {
    if overlay_open {
        return None;
    }
    let normalized = normalize_gesture(gesture).ok()?;
    data.shortcuts
        .iter()
        .filter(|s| {
            s.available
                && !s.effective_disabled()
                && !s.scope.eq_ignore_ascii_case("system")
                && (!s.scope.eq_ignore_ascii_case("tool")
                    || s.tool_id.eq_ignore_ascii_case(tool_id))
                && (s.context.is_empty() || s.context == context)
                && (!text_input || s.allow_in_text_input)
                && s.bindings_for_platform(&data.platform)
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(&normalized))
        })
        .max_by_key(|s| {
            (
                s.scope.eq_ignore_ascii_case("tool"),
                s.is_user,
                Reverse(s.id.to_ascii_lowercase()),
            )
        })
}

/// Returns CPUI shortcuts that should focus and select the command palette search input.
///
/// Honors user overrides and disabled states for `shell.command-palette.open` (never re-enabling
/// a disabled/overridden `Ctrl+K` binding), while always keeping local find shortcuts (`Ctrl/Cmd+F`
/// and `Ctrl/Cmd+L`) available inside the open palette overlay.
pub fn palette_search_shortcuts(data: &SnapshotData) -> Vec<Shortcut> {
    let mut shortcuts = Vec::new();
    let push_unique = |list: &mut Vec<Shortcut>, sc: Shortcut| {
        if !list.contains(&sc) {
            list.push(sc);
        }
    };

    let palette_def = data.shortcuts.iter().find(|s| {
        s.id.eq_ignore_ascii_case("shell.command-palette.open")
            || s.command_id.eq_ignore_ascii_case("shell.command-palette.open")
    });

    if let Some(def) = palette_def {
        if def.available && !def.effective_disabled() {
            for gesture in def.bindings_for_platform(&data.platform) {
                let winner = resolve_effective_shortcut(data, &gesture, "", "", true, false);
                if winner.is_some_and(|w| w.id.eq_ignore_ascii_case(&def.id))
                    && let Some(sc) = to_cpui_shortcut(&gesture)
                {
                    push_unique(&mut shortcuts, sc);
                }
            }
        }
    } else {
        push_unique(&mut shortcuts, Shortcut::command('k'));
        push_unique(&mut shortcuts, Shortcut::command('p').shift());
    }

    push_unique(&mut shortcuts, Shortcut::command('f'));
    push_unique(&mut shortcuts, Shortcut::command('l'));
    shortcuts
}

/// Editable draft state for one command's parameter form.
#[derive(Debug, Clone, Default)]
pub struct ParamDrafts {
    pub text: BTreeMap<String, String>,
    pub bools: BTreeMap<String, bool>,
}

impl ParamDrafts {
    pub fn from_params(params: &[ParamSpec]) -> Self {
        let mut drafts = Self::default();
        for p in params {
            if p.is_boolean() {
                drafts.bools.insert(p.id.clone(), p.default_bool);
            } else {
                drafts.text.insert(p.id.clone(), p.default_value.clone());
            }
        }
        drafts
    }

    pub fn validate_param(&self, param: &ParamSpec) -> Option<String> {
        if param.is_boolean() {
            return None;
        }
        let val = self.text.get(&param.id).map(String::as_str).unwrap_or("");
        if param.required && val.trim().is_empty() {
            return Some(format!("“{}”为必填项。", param.label));
        }
        if val.trim().is_empty() {
            return None;
        }
        if param.is_integer() && val.trim().parse::<i64>().is_err() {
            return Some(format!("“{}”必须是整数。", param.label));
        }
        if param.is_number() {
            match val.trim().parse::<f64>() {
                Ok(n) if n.is_finite() => {}
                _ => return Some(format!("“{}”必须是有限数值。", param.label)),
            }
        }
        None
    }

    pub fn validate_all(&self, params: &[ParamSpec]) -> Vec<(String, String)> {
        params
            .iter()
            .filter_map(|p| self.validate_param(p).map(|msg| (p.id.clone(), msg)))
            .collect()
    }

    /// Builds the validated JSON arguments object for emission.
    ///
    /// Matches `CommandParameterViewModel.ShouldEmit`: booleans, required params, and non-empty
    /// optional params are emitted with their declared JSON types.
    pub fn build_args(&self, params: &[ParamSpec]) -> Result<Value, Vec<(String, String)>> {
        let errors = self.validate_all(params);
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut obj = Map::new();
        for p in params {
            if p.is_boolean() {
                let checked = *self.bools.get(&p.id).unwrap_or(&p.default_bool);
                obj.insert(p.id.clone(), Value::Bool(checked));
                continue;
            }
            let val = self.text.get(&p.id).map(String::as_str).unwrap_or("");
            if !p.required && val.trim().is_empty() {
                continue;
            }
            let trimmed = val.trim();
            let node = if p.is_integer() {
                json!(trimmed.parse::<i64>().expect("validated integer"))
            } else if p.is_number() {
                json!(trimmed.parse::<f64>().expect("validated finite number"))
            } else {
                Value::String(val.to_owned())
            };
            obj.insert(p.id.clone(), node);
        }
        Ok(Value::Object(obj))
    }

    /// Builds a preview JSON object with password values redacted.
    pub fn build_redacted_preview(&self, params: &[ParamSpec]) -> Value {
        let mut obj = Map::new();
        for p in params {
            if p.is_boolean() {
                let checked = *self.bools.get(&p.id).unwrap_or(&p.default_bool);
                obj.insert(p.id.clone(), Value::Bool(checked));
                continue;
            }
            let val = self.text.get(&p.id).map(String::as_str).unwrap_or("");
            if !p.required && val.trim().is_empty() {
                continue;
            }
            if p.is_password() {
                obj.insert(
                    p.id.clone(),
                    Value::String(if val.is_empty() {
                        String::new()
                    } else {
                        "••••••".to_owned()
                    }),
                );
            } else if p.is_integer() {
                match val.trim().parse::<i64>() {
                    Ok(n) => {
                        obj.insert(p.id.clone(), json!(n));
                    }
                    Err(_) => {
                        obj.insert(p.id.clone(), Value::String(val.to_owned()));
                    }
                }
            } else if p.is_number() {
                match val.trim().parse::<f64>() {
                    Ok(n) if n.is_finite() => {
                        obj.insert(p.id.clone(), json!(n));
                    }
                    _ => {
                        obj.insert(p.id.clone(), Value::String(val.to_owned()));
                    }
                }
            } else {
                obj.insert(p.id.clone(), Value::String(val.to_owned()));
            }
        }
        Value::Object(obj)
    }

    /// Reconciles drafts with a refreshed parameter list, keeping existing edits for unchanged
    /// parameter IDs/types while seeding new defaults and pruning removed parameters.
    pub fn sync_with_params(&mut self, params: &[ParamSpec]) {
        let mut keep_text = BTreeMap::new();
        let mut keep_bools = BTreeMap::new();
        for p in params {
            if p.is_boolean() {
                let val = self.bools.remove(&p.id).unwrap_or(p.default_bool);
                keep_bools.insert(p.id.clone(), val);
            } else {
                let val = self
                    .text
                    .remove(&p.id)
                    .unwrap_or_else(|| p.default_value.clone());
                keep_text.insert(p.id.clone(), val);
            }
        }
        self.text = keep_text;
        self.bools = keep_bools;
    }

    /// Produces a deterministic unredacted signature of current draft values for invalidating
    /// dry-run/danger confirmations whenever any input (including password text) changes.
    pub fn build_raw_signature(&self, params: &[ParamSpec]) -> String {
        let mut obj = Map::new();
        for p in params {
            if p.is_boolean() {
                let checked = *self.bools.get(&p.id).unwrap_or(&p.default_bool);
                obj.insert(p.id.clone(), Value::Bool(checked));
            } else {
                let val = self
                    .text
                    .get(&p.id)
                    .map(String::as_str)
                    .unwrap_or(&p.default_value);
                obj.insert(p.id.clone(), Value::String(val.to_owned()));
            }
        }
        serde_json::to_string(&Value::Object(obj)).unwrap_or_default()
    }
}

/// Builds a compact map of `command_id -> display shortcut hint` for the current platform,
/// honoring scope/user-override/ID precedence.
pub fn shortcut_hint_map(data: &SnapshotData) -> BTreeMap<String, String> {
    let mut ranked: Vec<&ShortcutSpec> = data
        .shortcuts
        .iter()
        .filter(|s| s.available && !s.effective_disabled())
        .collect();
    ranked.sort_by_key(|s| {
        (
            !s.scope.eq_ignore_ascii_case("tool"),
            !s.is_user,
            s.id.to_ascii_lowercase(),
        )
    });

    let mut map = BTreeMap::new();
    for s in ranked {
        let display = s.display_bindings(&data.platform);
        if display == "未绑定" {
            continue;
        }
        if !s.command_id.is_empty() {
            map.entry(s.command_id.to_ascii_lowercase())
                .or_insert_with(|| display.clone());
        }
        map.entry(s.id.to_ascii_lowercase()).or_insert(display);
    }
    map
}

fn parse_command(val: &Value) -> Option<CommandSpec> {
    let obj = val.as_object()?;
    let id = get_string(val, "id");
    if id.is_empty() {
        return None;
    }
    let title = non_empty_or(get_string(val, "title"), &id);
    let subtitle = get_string(val, "subtitle");
    let module = get_string(val, "module");
    let tool_id = get_string(val, "toolId");
    let route = get_string(val, "route");
    let kind = non_empty_or(get_string(val, "kind"), "command");
    let mut requires_elevation = obj
        .get("requiresElevation")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let execution = match obj.get("execution") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "confirm".to_owned(),
        Some(Value::Object(map)) => {
            if map
                .get("requiresElevation")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                requires_elevation = true;
            }
            let mut parts: Vec<String> = Vec::new();
            for key in ["type", "mode", "strategy", "kind"] {
                if let Some(s) = map.get(key).and_then(Value::as_str) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty()
                        && !parts.iter().any(|p| p.eq_ignore_ascii_case(trimmed))
                    {
                        parts.push(trimmed.to_owned());
                    }
                }
            }
            if map
                .get("dynamic")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                && !parts.iter().any(|p| p.eq_ignore_ascii_case("dynamic"))
            {
                parts.push("dynamic".to_owned());
            }
            if map.get("dryRun").and_then(Value::as_bool).unwrap_or(false)
                && !parts.iter().any(|p| p.to_ascii_lowercase().contains("dry"))
            {
                parts.push("dry_run".to_owned());
            }
            if (map
                .get("requiresConfirmation")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || map
                    .get("confirm")
                    .and_then(Value::as_bool)
                    .unwrap_or(false))
                && !parts
                    .iter()
                    .any(|p| p.to_ascii_lowercase().contains("confirm"))
            {
                parts.push("confirm".to_owned());
            }
            parts.join(" ")
        }
        _ => String::new(),
    };
    let execution = if obj.get("dynamic").and_then(Value::as_bool).unwrap_or(false)
        && !execution.to_ascii_lowercase().contains("dynamic")
    {
        if execution.is_empty() {
            "dynamic".to_owned()
        } else {
            format!("{execution} dynamic")
        }
    } else {
        execution
    };
    let parameters = obj
        .get("parameters")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_param).collect())
        .unwrap_or_default();

    let (mut danger, mut danger_reason) = match obj.get("danger") {
        Some(Value::Bool(b)) => (*b, String::new()),
        Some(Value::String(s)) => {
            let lower = s.to_ascii_lowercase();
            let flag = lower.contains("danger")
                || lower.contains("high")
                || lower.contains("critical")
                || lower.contains("elevat")
                || lower.contains("destructive")
                || lower == "true";
            (flag, if flag { s.clone() } else { String::new() })
        }
        _ => (false, String::new()),
    };

    let risk_label = get_string(val, "riskLabel");
    if !risk_label.is_empty() {
        let lower = risk_label.to_ascii_lowercase();
        if lower.contains("broker") || lower.contains("elevat") || lower.contains("danger") {
            if danger_reason.is_empty() {
                danger_reason = risk_label;
            }
            if lower.contains("danger") {
                danger = true;
            }
        }
    }

    let (disabled, disabled_reason) = parse_disabled_state(val);

    Some(CommandSpec {
        id,
        title,
        subtitle,
        module,
        tool_id,
        route,
        kind,
        execution,
        parameters,
        danger,
        danger_reason,
        requires_elevation,
        disabled,
        disabled_reason,
    })
}

fn parse_param(val: &Value) -> Option<ParamSpec> {
    let id = get_string(val, "id");
    if id.is_empty() {
        return None;
    }
    let label = non_empty_or(get_string(val, "label"), &id);
    let param_type = non_empty_or(get_string(val, "type"), "text");
    let required = val
        .get("required")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (default_value, default_bool) = match val.get("defaultValue") {
        Some(Value::Bool(b)) => (if *b { "true" } else { "false" }.to_owned(), *b),
        Some(Value::Number(n)) => (n.to_string(), false),
        Some(Value::String(s)) => {
            let b = s.eq_ignore_ascii_case("true");
            (s.clone(), b)
        }
        _ => (String::new(), false),
    };

    Some(ParamSpec {
        id,
        label,
        param_type,
        required,
        default_value,
        default_bool,
    })
}

fn parse_tool(val: &Value) -> Option<ToolSpec> {
    let id = get_string(val, "id");
    if id.is_empty() {
        return None;
    }
    let title = non_empty_or(get_string(val, "title"), &id);
    let description = get_string(val, "description");
    let route = get_string(val, "route");
    let (disabled, disabled_reason) = parse_disabled_state(val);
    Some(ToolSpec {
        id,
        title,
        description,
        route,
        disabled,
        disabled_reason,
    })
}

fn parse_shortcut(val: &Value) -> Option<ShortcutSpec> {
    let obj = val.as_object()?;
    let id = get_string(val, "id");
    if id.is_empty() {
        return None;
    }
    let command_id = non_empty_or(get_string(val, "commandId"), &id);
    let title = non_empty_or(get_string(val, "title"), &id);
    let tool_id = get_string(val, "toolId");
    let context = get_string(val, "context");
    let scope = non_empty_or(get_string(val, "scope"), "application");
    let owner = non_empty_or(
        get_string(val, "owner"),
        if !tool_id.is_empty() {
            &tool_id
        } else if scope.eq_ignore_ascii_case("system") {
            "系统"
        } else {
            "MyPowerTools"
        },
    );
    let description = get_string(val, "description");

    let parse_binding_list = |key: &str| -> Option<Vec<ShortcutBinding>> {
        let arr = obj.get(key)?.as_array()?;
        let mut out = Vec::with_capacity(arr.len());
        for entry in arr {
            let g = get_string(entry, "gesture");
            if g.is_empty() {
                continue;
            }
            let platform =
                normalize_platform(&get_string(entry, "platform")).unwrap_or_else(|_| "all".to_owned());
            let gesture = normalize_gesture(&g).unwrap_or(g);
            out.push(ShortcutBinding { gesture, platform });
        }
        Some(out)
    };

    let flat_bindings = || -> Vec<ShortcutBinding> {
        let raw = get_string(val, "gesture");
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "—" {
            return Vec::new();
        }
        trimmed
            .split(" / ")
            .flat_map(|s| s.lines())
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "—")
            .map(|g| ShortcutBinding {
                gesture: normalize_gesture(g).unwrap_or_else(|_| g.to_owned()),
                platform: "all".to_owned(),
            })
            .collect()
    };

    let default_bindings = parse_binding_list("defaultBindings").unwrap_or_else(flat_bindings);
    let bindings = parse_binding_list("bindings").unwrap_or_else(flat_bindings);
    let is_user = obj.get("isUser").and_then(Value::as_bool).unwrap_or(false);
    let disabled = obj.get("disabled").and_then(Value::as_bool).unwrap_or(false);
    let enabled_by_default = obj
        .get("enabledByDefault")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let available = obj
        .get("available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let allow_in_text_input = obj
        .get("allowInTextInput")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(ShortcutSpec {
        id,
        command_id,
        title,
        owner,
        scope,
        tool_id,
        context,
        description,
        bindings,
        default_bindings,
        is_user,
        disabled,
        enabled_by_default,
        available,
        allow_in_text_input,
    })
}

fn parse_registration(val: &Value) -> Option<RegistrationSpec> {
    let shortcut_id = get_string(val, "shortcutId");
    if shortcut_id.is_empty() {
        return None;
    }
    Some(RegistrationSpec {
        shortcut_id,
        requested_gesture: get_string(val, "requestedGesture"),
        actual_gesture: get_string(val, "actualGesture"),
        state: non_empty_or(get_string(val, "state"), "pending"),
        message: get_string(val, "message"),
    })
}

fn get_string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_default()
}

fn parse_disabled_state(val: &Value) -> (bool, String) {
    let disabled_flag = val
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled_false = val
        .get("enabled")
        .and_then(Value::as_bool)
        .is_some_and(|enabled| !enabled);
    let available_false = val
        .get("available")
        .and_then(Value::as_bool)
        .is_some_and(|available| !available);
    let state = get_string(val, "state");
    let state_disabled = matches!(
        state.trim().to_ascii_lowercase().as_str(),
        "disabled" | "unavailable" | "paused"
    );
    let disabled = disabled_flag || enabled_false || available_false || state_disabled;
    let reason = if disabled {
        let r = get_string(val, "disabledReason");
        if !r.is_empty() {
            r
        } else {
            get_string(val, "stateReason")
        }
    } else {
        String::new()
    };
    (disabled, reason)
}

fn parse_recent(value: &Value) -> Vec<String> {
    let arr = value
        .get("recent")
        .or_else(|| value.get("recentCommands"))
        .and_then(Value::as_array);
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for entry in arr {
        let Some(raw) = entry.as_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Rewrites internal elevation/Broker/install wording into plain Chinese guidance.
pub fn plain_reason_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if contains_restricted_jargon(trimmed) {
        return "当前操作需在对应工具页面核对状态后再试，常规功能可继续使用".to_owned();
    }
    trimmed.to_owned()
}

/// Rewrites internal item subtitles/descriptions containing admin/Broker/install wording.
pub fn plain_item_summary(raw: &str, requires_confirmation: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if contains_restricted_jargon(trimmed) {
        return if requires_confirmation {
            "受控变更 · 点击查看预览并确认".to_owned()
        } else {
            "点击查看操作预览与下一步".to_owned()
        };
    }
    trimmed.to_owned()
}

/// Rewrites internal risk reasons (such as `"Broker approval"`) into plain Chinese.
pub fn plain_danger_reason(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || contains_restricted_jargon(trimmed) {
        return "涉及重要数据或系统状态变更".to_owned();
    }
    trimmed.to_owned()
}

fn contains_restricted_jargon(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const ASCII_TERMS: [&str; 9] = [
        "broker",
        "admin",
        "administrator",
        "elevat",
        "uac",
        "not installed",
        "install",
        "missing",
        "privilege",
    ];
    if ASCII_TERMS.iter().any(|term| lower.contains(term)) {
        return true;
    }
    const CJK_TERMS: [&str; 10] = [
        "管理员",
        "提权",
        "未安装",
        "请安装",
        "先安装",
        "需要安装",
        "重新安装",
        "缺失",
        "缺少",
        "权限不足",
    ];
    CJK_TERMS.iter().any(|term| text.contains(term))
}

fn non_empty_or(value: String, fallback: &str) -> String {
    if value.trim().is_empty() {
        fallback.to_owned()
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_conflict_overrides_by_scope_user_and_id() {
        let snap = json!({
            "platform": "windows",
            "shortcuts": [
                {
                    "id": "shell.b",
                    "commandId": "cmd.b",
                    "title": "默认操作 B",
                    "scope": "application",
                    "gesture": "Ctrl+K",
                    "isUser": false
                },
                {
                    "id": "shell.z",
                    "commandId": "cmd.z",
                    "title": "用户覆盖 Z",
                    "scope": "application",
                    "gesture": "Ctrl+K",
                    "isUser": true
                },
                {
                    "id": "tool.a.act",
                    "title": "工具动作",
                    "scope": "tool",
                    "toolId": "tool-a",
                    "context": "editor",
                    "gesture": "Ctrl+K",
                    "isUser": false
                }
            ]
        });
        let data = parse_snapshot(&snap);
        let winner = resolve_effective_shortcut(&data, "Ctrl+K", "", "", false, false).unwrap();
        assert_eq!(winner.id, "shell.z");

        // Tool scope outranks application scope even when application has a user override.
        let tool_winner =
            resolve_effective_shortcut(&data, "Ctrl+K", "tool-a", "editor", false, false).unwrap();
        assert_eq!(tool_winner.id, "tool.a.act");

        // Overlay open blocks resolution completely.
        assert!(resolve_effective_shortcut(&data, "Ctrl+K", "tool-a", "editor", false, true).is_none());

        let rows = build_shortcut_rows(&data);
        let z_row = rows.iter().find(|r| r.spec.id == "shell.z").unwrap();
        let b_row = rows.iter().find(|r| r.spec.id == "shell.b").unwrap();
        assert!(z_row.overridden_by.is_none());
        assert_eq!(z_row.overrides, vec!["默认操作 B"]);
        assert_eq!(b_row.overridden_by.as_deref(), Some("用户覆盖 Z"));
    }

    #[test]
    fn disabled_or_overridden_palette_shortcut_is_not_re_enabled() {
        let disabled = parse_snapshot(&json!({
            "platform": "windows",
            "shortcuts": [
                {
                    "id": "shell.command-palette.open",
                    "title": "Search",
                    "scope": "application",
                    "gesture": "Ctrl+K",
                    "disabled": true,
                    "isUser": true,
                    "allowInTextInput": true
                }
            ]
        }));
        let shortcuts = palette_search_shortcuts(&disabled);
        assert!(!shortcuts.contains(&Shortcut::new('k').ctrl()));
        assert!(shortcuts.contains(&Shortcut::command('f')));
    }

    #[test]
    fn syncs_param_drafts_and_detects_password_signature_changes() {
        let cmd_v1 = parse_command(&json!({
            "id": "op",
            "parameters": [
                { "id": "name", "type": "text", "defaultValue": "a" },
                { "id": "token", "type": "password", "defaultValue": "old" },
                { "id": "obsolete", "type": "text", "defaultValue": "x" }
            ]
        }))
        .unwrap();
        let mut drafts = ParamDrafts::from_params(&cmd_v1.parameters);
        drafts.text.insert("name".to_owned(), "edited".to_owned());
        let sig1 = drafts.build_raw_signature(&cmd_v1.parameters);
        drafts.text.insert("token".to_owned(), "new".to_owned());
        let sig2 = drafts.build_raw_signature(&cmd_v1.parameters);
        assert_ne!(sig1, sig2);

        let cmd_v2 = parse_command(&json!({
            "id": "op",
            "parameters": [
                { "id": "name", "type": "text", "defaultValue": "a" },
                { "id": "added", "type": "boolean", "defaultValue": true }
            ]
        }))
        .unwrap();
        drafts.sync_with_params(&cmd_v2.parameters);
        assert_eq!(drafts.text.get("name").map(String::as_str), Some("edited"));
        assert!(!drafts.text.contains_key("obsolete"));
        assert_eq!(drafts.bools.get("added"), Some(&true));
    }

    #[test]
    fn parses_disabled_commands_and_tools_and_recent_list() {
        let data = parse_snapshot(&json!({
            "recent": ["cmd.b", "tool.x", "CMD.B"],
            "tools": [
                { "id": "tool.x", "title": "X", "state": "disabled", "disabledReason": "维护中" }
            ],
            "commands": [
                { "id": "cmd.b", "title": "B", "enabled": false, "riskLabel": "Broker approval" }
            ]
        }));
        assert_eq!(data.recent, vec!["cmd.b", "tool.x"]);
        assert!(data.tools[0].disabled);
        assert_eq!(data.tools[0].disabled_reason, "维护中");
        assert!(data.commands[0].is_disabled());
        assert!(data.commands[0].requires_confirmation());
    }
}
