use crate::tip::{MAX_ENABLED_COUNT, ParsedTipString};
use cpui::{IconName, Tone, Ui};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum UiHotkey {
    #[default]
    LeftAltShift,
    CtrlShift,
    GraveAccent,
    NotAssigned,
}

impl UiHotkey {
    fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "left-alt-shift" => Some(Self::LeftAltShift),
            "ctrl-shift" => Some(Self::CtrlShift),
            "grave-accent" => Some(Self::GraveAccent),
            "not-assigned" => Some(Self::NotAssigned),
            _ => None,
        }
    }

    fn wire(self) -> &'static str {
        match self {
            Self::LeftAltShift => "left-alt-shift",
            Self::CtrlShift => "ctrl-shift",
            Self::GraveAccent => "grave-accent",
            Self::NotAssigned => "not-assigned",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::LeftAltShift => "左 Alt + Shift",
            Self::CtrlShift => "Ctrl + Shift",
            Self::GraveAccent => "波浪号键 ` ~",
            Self::NotAssigned => "未分配",
        }
    }
}

const HOTKEY_OPTIONS: [(UiHotkey, &str); 4] = [
    (UiHotkey::LeftAltShift, "左 Alt + Shift"),
    (UiHotkey::CtrlShift, "Ctrl + Shift"),
    (UiHotkey::GraveAccent, "波浪号键 ` ~"),
    (UiHotkey::NotAssigned, "未分配"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
struct CatalogItem {
    tip: String,
    language_name: String,
    display_name: String,
    kind_label: String,
}

impl CatalogItem {
    fn summary(&self) -> String {
        format!("{} · {}", self.language_name, self.display_name)
    }

    fn matches(&self, filter_lower: &str) -> bool {
        if filter_lower.is_empty() {
            return true;
        }
        self.display_name.to_lowercase().contains(filter_lower)
            || self.language_name.to_lowercase().contains(filter_lower)
            || self.tip.to_lowercase().contains(filter_lower)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ManagedRow {
    tip: String,
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SavedPlan {
    enabled: Vec<String>,
    default_tip: String,
    language_hotkey: UiHotkey,
    layout_hotkey: UiHotkey,
    win_space_maps_to_shift: bool,
}

impl Default for SavedPlan {
    fn default() -> Self {
        Self {
            enabled: Vec::new(),
            default_tip: String::new(),
            language_hotkey: UiHotkey::LeftAltShift,
            layout_hotkey: UiHotkey::CtrlShift,
            win_space_maps_to_shift: false,
        }
    }
}

#[derive(Clone, Debug)]
struct ConflictBanner {
    severity: String,
    message: String,
}

#[derive(Clone, Debug)]
struct BackupInfo {
    created_at: String,
    relative_path: String,
    plan: SavedPlan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TaskInfo {
    installed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActionGate {
    enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RemapActionUiState {
    state: String,
    installed: bool,
    // Runtime install/migrate/uninstall actions request UAC and are intentionally
    // disabled in daily UI; the Win+Space helper is maintained by app install/update.
    toggle_action: ActionGate,
    verify_action: ActionGate,
}

impl RemapActionUiState {
    fn is_ready(&self) -> bool {
        self.installed && self.state == "installed-rust"
    }

    fn state_badge_label(&self) -> &'static str {
        match self.state.as_str() {
            "installed-rust" if self.installed => "已就绪",
            "installed-rust" | "migration-required" | "stale-state" => "随更新刷新",
            "not-installed"
            | "remap-missing"
            | "legacy-remap-only"
            | "broker-missing"
            | "legacy-broker-only" => "随更新维护",
            "untrusted-host" => "待修复校验",
            _ => "仅支持 Windows",
        }
    }

    fn maintenance_status_text(&self, win_space_on: bool) -> &'static str {
        match self.state.as_str() {
            "installed-rust" if self.installed && win_space_on => {
                "Win+Space 辅助按键已就绪，可随时切换并点击「应用」。"
            }
            "installed-rust" if self.installed => {
                "Win+Space 辅助按键已就绪，开启后点击「应用」生效。"
            }
            "untrusted-host" => {
                "Win+Space 辅助按键未通过本地校验，已暂停启用；程序修复或更新时会自动恢复。上方输入法与快捷键可正常使用。"
            }
            "installed-rust" | "migration-required" | "stale-state" if win_space_on => {
                "已勾选 Win+Space 偏好；辅助按键会在程序更新时自动刷新，当前暂未生效。上方输入法与快捷键可直接使用。"
            }
            "installed-rust" | "migration-required" | "stale-state" => {
                "Win+Space 辅助按键会在程序更新时自动刷新，日常无需手动操作。上方输入法与快捷键可直接使用。"
            }
            "not-installed"
            | "remap-missing"
            | "legacy-remap-only"
            | "broker-missing"
            | "legacy-broker-only"
                if win_space_on =>
            {
                "已勾选 Win+Space 偏好；辅助按键由程序统一维护并随更新自动配置，当前暂未生效。上方输入法与快捷键可直接使用。"
            }
            "not-installed"
            | "remap-missing"
            | "legacy-remap-only"
            | "broker-missing"
            | "legacy-broker-only" => {
                "Win+Space 辅助按键由程序统一维护并随更新自动配置，日常无需手动操作。上方输入法与快捷键可直接使用。"
            }
            _ => "当前系统不支持 Windows Win+Space 辅助按键。",
        }
    }

    fn needs_attention(&self) -> bool {
        self.state == "untrusted-host"
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingConfirm {
    Rollback {
        relative_path: String,
        created_at: String,
    },
}

#[derive(Default)]
pub struct Page {
    initial_query_sent: bool,
    awaiting_response: bool,
    saw_busy: bool,
    has_snapshot: bool,
    last_snapshot_value: Option<Value>,
    last_remap_value: Option<Value>,
    platform: String,
    catalog: HashMap<String, CatalogItem>,
    managed_order: Vec<String>,
    managed_rows: Vec<ManagedRow>,
    saved: SavedPlan,
    default_tip: String,
    language_hotkey: UiHotkey,
    layout_hotkey: UiHotkey,
    win_space_maps_to_shift: bool,
    include_all_keyboard_layouts: bool,
    selected_tip: Option<String>,
    filter_text: String,
    add_panel_open: bool,
    external_change_notice: bool,
    conflicts: Vec<ConflictBanner>,
    task_info: Option<TaskInfo>,
    remap_actions: Option<RemapActionUiState>,
    pending_confirm: Option<PendingConfirm>,
    last_backup: Option<BackupInfo>,
    last_apply_notice: Option<String>,
    draft_notice: Option<String>,
}

impl Page {
    pub fn show(
        &mut self,
        ui: &mut Ui<'_>,
        snapshot: &Value,
    ) -> Option<(String, Value)> {
        let busy = snapshot.get("_busy").and_then(Value::as_bool).unwrap_or(false);
        let error = snapshot
            .get("_error")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let command = snapshot.get("_command").and_then(Value::as_str);

        if busy {
            self.saw_busy = true;
        }

        if let Some(snap_val) = snapshot.get("snapshot").filter(|v| v.is_object()) {
            let changed = self.last_snapshot_value.as_ref() != Some(snap_val);
            let completed = self.awaiting_response && !busy && self.saw_busy;
            if changed || completed {
                self.ingest_response(snapshot, snap_val, command);
            }
        } else if let Some(remap_val) = snapshot.get("remapActions").filter(|v| v.is_object()) {
            let changed = self.last_remap_value.as_ref() != Some(remap_val);
            let completed = self.awaiting_response && !busy && self.saw_busy;
            if changed || completed {
                self.ingest_remap_only(snapshot, remap_val, command);
            }
        } else if self.awaiting_response && !busy && error.is_some() {
            self.awaiting_response = false;
            self.saw_busy = false;
        }

        let mut emit: Option<(String, Value)> = None;

        // Safe one-shot initial read when host passes initial `{}` (never writes).
        if !self.initial_query_sent
            && !busy
            && error.is_none()
            && !self.has_snapshot
            && snapshot.get("snapshot").is_none()
        {
            self.initial_query_sent = true;
            emit = Some(self.snapshot_command());
        }

        let is_windows = self.platform.eq_ignore_ascii_case("windows");
        let is_dirty = self.is_dirty();
        let validation_error = self.validation_error();
        let can_interact = !busy;
        let can_apply =
            !busy && self.has_snapshot && is_windows && is_dirty && validation_error.is_none();

        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().p(12).gap(10).children(|ui| {
                // Compact toolbar (no global title/navigation).
                let t = ui.theme();
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(8)
                    .gap(8)
                    .bg_surface()
                    .bordered()
                    .rounded_md()
                    .items_center()
                    .children(|ui| {
                        let enabled_count = self.managed_rows.iter().filter(|r| r.enabled).count();
                        if busy {
                            ui.spinner();
                            ui.text("正在执行操作…").text_sm().muted();
                        } else if !self.has_snapshot {
                            ui.badge("未加载").icon(IconName::Info);
                            ui.text("点击刷新读取当前用户输入法列表").text_sm().muted();
                        } else if !is_windows {
                            ui.badge("仅支持 Windows").warning().icon(IconName::Warning);
                            ui.text("当前平台不支持读取或修改 Windows 输入法").text_sm().muted();
                        } else {
                            if is_dirty {
                                ui.badge("有未应用更改").warning().icon(IconName::Edit);
                            } else {
                                ui.badge("已同步").success().icon(IconName::Check);
                            }
                            ui.text(format!(
                                "管理 {} 项 · 启用 {} 项 · 默认：{}",
                                self.managed_rows.len(),
                                enabled_count,
                                self.display_name(&self.default_tip)
                            ))
                            .text_sm()
                            .text_color(t.muted_foreground)
                            .truncate();
                        }

                        ui.spacer();

                        if ui
                            .button("刷新")
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .disabled(!can_interact)
                            .clicked()
                        {
                            self.external_change_notice = false;
                            self.last_apply_notice = None;
                            emit = Some(self.snapshot_command());
                        }
                        if ui
                            .button("放弃更改")
                            .outline()
                            .small()
                            .disabled(!can_interact || !is_dirty)
                            .clicked()
                        {
                            self.discard_draft();
                        }
                        if ui
                            .button("应用")
                            .primary()
                            .small()
                            .disabled(!can_apply)
                            .tooltip("按当前草稿写入当前 Windows 用户设置（自动备份并在失败时回滚）")
                            .clicked()
                            && let Some(args) = self.build_apply_args()
                        {
                            self.last_apply_notice = None;
                            emit = Some(("ime-manager.apply".to_owned(), args));
                        }
                    });

                // Inline banners.
                if let Some(err) = error {
                    ui.alert(err).danger().title("执行失败");
                }
                if self.external_change_notice
                    && ui
                        .alert("检测到系统输入法设置已变更；保留当前草稿，点「刷新」可重新读取。")
                        .warning()
                        .closable()
                        .closed()
                {
                    self.external_change_notice = false;
                }
                if let Some(msg) = self.last_apply_notice.clone()
                    && ui.alert(msg).success().closable().closed()
                {
                    self.last_apply_notice = None;
                }
                if let Some(msg) = self.draft_notice.clone()
                    && ui.alert(msg).closable().closed()
                {
                    self.draft_notice = None;
                }
                if let Some(err) = validation_error.as_deref()
                    && self.has_snapshot
                    && is_windows
                {
                    ui.alert(err).danger().title("草稿校验未通过");
                }

                // Conflicts card.
                let live_conflicts = self.active_conflicts();
                for conflict in &live_conflicts {
                    let tone = if conflict.severity == "error" {
                        Tone::Danger
                    } else {
                        Tone::Warning
                    };
                    ui.alert(&conflict.message).tone(tone);
                }

                if !self.has_snapshot {
                    ui.column()
                        .w_fill()
                        .min_h(180)
                        .bg_surface()
                        .bordered()
                        .rounded_lg()
                        .children(|ui| {
                            ui.empty("尚未读取输入法配置")
                                .icon(IconName::Info)
                                .description("点击「读取列表」查看当前 Windows 用户的输入法、默认项和切换快捷键。")
                                .children(|ui| {
                                    if ui
                                        .button("读取列表")
                                        .icon(IconName::Refresh)
                                        .primary()
                                        .small()
                                        .disabled(!can_interact)
                                        .clicked()
                                    {
                                        emit = Some(self.snapshot_command());
                                    }
                                });
                        });
                    return;
                }

                if !is_windows {
                    ui.column()
                        .w_fill()
                        .min_h(160)
                        .bg_surface()
                        .bordered()
                        .rounded_lg()
                        .children(|ui| {
                            ui.empty("输入法管理器仅支持 Windows")
                                .icon(IconName::Warning)
                                .description("Windows 的输入法列表、默认项和切换顺序按当前用户保存，当前系统没有对应设置。");
                        });
                    return;
                }

                // Main managed list + action column.
                ui.row()
                    .w_fill()
                    .gap(10)
                    .items_start()
                    .children(|ui| {
                        ui.column()
                            .w_fill()
                            .p(12)
                            .gap(8)
                            .bg_surface()
                            .bordered()
                            .rounded_lg()
                            .disabled(!can_interact)
                            .children(|ui| {
                                ui.row().w_fill().items_center().children(|ui| {
                                    ui.text("已管理输入法（可拖拽或用按钮调整顺序）").font_semibold();
                                    ui.spacer();
                                    ui.text("取消勾选仅在应用后停用，条目仍留在这里")
                                        .text_sm()
                                        .muted();
                                });

                                if self.managed_rows.is_empty() {
                                    ui.column().w_fill().py(20).items_center().children(|ui| {
                                        ui.text("列表为空，请点击右侧「添加」加入可用输入法。")
                                            .text_sm()
                                            .muted();
                                    });
                                } else {
                                    let default_tip = self.default_tip.clone();
                                    let selected_tip = self.selected_tip.clone();
                                    let catalog = &self.catalog;
                                    let mut clicked_tip: Option<String> = None;
                                    let mut toggled = false;

                                    let moved = ui
                                        .reorderable(&mut self.managed_rows, |r| r.tip.clone())
                                        .gap(6)
                                        .w_fill()
                                        .show(|ui, row, resp| {
                                            if resp.clicked() {
                                                clicked_tip = Some(row.tip.clone());
                                            }
                                            let is_selected = selected_tip
                                                .as_deref()
                                                .is_some_and(|s| s.eq_ignore_ascii_case(&row.tip));
                                            let is_default =
                                                row.tip.eq_ignore_ascii_case(&default_tip);
                                            let info = catalog.get(&row.tip.to_ascii_uppercase());
                                            let summary = info
                                                .map(CatalogItem::summary)
                                                .unwrap_or_else(|| row.tip.clone());
                                            let kind_label = info
                                                .map(|i| i.kind_label.as_str())
                                                .unwrap_or("输入法");
                                            let bg = if is_selected {
                                                t.muted
                                            } else {
                                                t.surface
                                            };
                                            let border = if is_selected {
                                                t.accent
                                            } else {
                                                t.border
                                            };

                                            ui.row()
                                                .w_fill()
                                                .px(10)
                                                .py(7)
                                                .gap(8)
                                                .items_center()
                                                .bg(bg)
                                                .border(1, border)
                                                .rounded_md()
                                                .children(|ui| {
                                                    if ui
                                                        .checkbox(&mut row.enabled, "")
                                                        .aria_label(&summary)
                                                        .changed()
                                                    {
                                                        toggled = true;
                                                        clicked_tip = Some(row.tip.clone());
                                                    }
                                                    ui.column().w_fill().gap(2).children(|ui| {
                                                        ui.text(&summary).font_medium().truncate();
                                                        ui.row().gap(6).items_center().children(
                                                            |ui| {
                                                                ui.text(kind_label)
                                                                    .text_sm()
                                                                    .muted();
                                                                ui.text(&row.tip)
                                                                    .text_sm()
                                                                    .mono()
                                                                    .muted()
                                                                    .truncate();
                                                            },
                                                        );
                                                    });
                                                    if is_default {
                                                        ui.badge("默认").primary();
                                                    } else if !row.enabled {
                                                        ui.badge("将停用");
                                                    }
                                                });
                                        });

                                    if let Some(tip) = clicked_tip {
                                        self.selected_tip = Some(tip);
                                    }
                                    if moved.is_some() {
                                        self.sync_managed_order();
                                    }
                                    if toggled {
                                        self.ensure_default_checked();
                                    }
                                }
                            });

                        // Right action buttons.
                        ui.column()
                            .w(112)
                            .gap(6)
                            .disabled(!can_interact)
                            .children(|ui| {
                                let has_sel = self.selected_index().is_some();
                                let sel_idx = self.selected_index();
                                let can_up = sel_idx.is_some_and(|i| i > 0);
                                let can_down = sel_idx
                                    .is_some_and(|i| i + 1 < self.managed_rows.len());

                                if ui
                                    .button("上移")
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(!can_up)
                                    .clicked()
                                {
                                    self.move_selected(-1);
                                }
                                if ui
                                    .button("下移")
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(!can_down)
                                    .clicked()
                                {
                                    self.move_selected(1);
                                }
                                if ui
                                    .button("设为默认")
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(!has_sel)
                                    .clicked()
                                {
                                    self.set_selected_default();
                                }
                                if ui
                                    .button("全选")
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(self.managed_rows.is_empty())
                                    .clicked()
                                {
                                    self.set_all_enabled(true);
                                }
                                if ui
                                    .button("反选")
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .disabled(self.managed_rows.is_empty())
                                    .clicked()
                                {
                                    self.invert_selection();
                                }
                                if ui
                                    .button(if self.add_panel_open {
                                        "收起添加"
                                    } else {
                                        "添加"
                                    })
                                    .icon(IconName::Plus)
                                    .outline()
                                    .small()
                                    .w_fill()
                                    .clicked()
                                {
                                    self.add_panel_open = !self.add_panel_open;
                                }
                            });
                    });

                // Add installed input method panel.
                if self.add_panel_open {
                    ui.column()
                        .w_fill()
                        .p(12)
                        .gap(8)
                        .bg_surface()
                        .bordered()
                        .rounded_lg()
                        .disabled(!can_interact)
                        .children(|ui| {
                            ui.row().w_fill().items_center().children(|ui| {
                                ui.text("添加可用输入法").font_semibold();
                                ui.spacer();
                                if ui
                                    .checkbox(
                                        &mut self.include_all_keyboard_layouts,
                                        "显示全部键盘布局",
                                    )
                                    .changed()
                                {
                                    emit = Some(self.snapshot_command());
                                }
                            });
                            ui.text_input(&mut self.filter_text)
                                .placeholder("筛选名称、语言或标识")
                                .icon(IconName::Search)
                                .clearable()
                                .small()
                                .w_fill();

                            let available = self.filtered_available();
                            if available.is_empty() {
                                ui.text("没有匹配的可添加输入法或键盘布局。")
                                    .text_sm()
                                    .muted();
                            } else {
                                let mut to_add: Option<String> = None;
                                if available.len() > 4 {
                                    ui.scroll().w_fill().h(176).gap(4).children(|ui| {
                                        to_add = render_available_rows(ui, &available);
                                    });
                                } else {
                                    ui.column().w_fill().gap(4).children(|ui| {
                                        to_add = render_available_rows(ui, &available);
                                    });
                                }
                                if let Some(tip) = to_add {
                                    self.add_managed_tip(tip);
                                }
                            }
                        });
                }

                // Shortcuts & Win+Space remap section.
                ui.column()
                    .w_fill()
                    .p(12)
                    .gap(8)
                    .bg_surface()
                    .bordered()
                    .rounded_lg()
                    .disabled(!can_interact)
                    .children(|ui| {
                        ui.text("切换快捷键与 Win+Space").font_semibold();
                        ui.flow().gap(16).items_center().children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("语言切换").text_sm().muted();
                                ui.select(&mut self.language_hotkey, &HOTKEY_OPTIONS)
                                    .small()
                                    .w(168)
                                    .aria_label("语言切换");
                            });
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text("布局切换").text_sm().muted();
                                ui.select(&mut self.layout_hotkey, &HOTKEY_OPTIONS)
                                    .small()
                                    .w(168)
                                    .aria_label("布局切换");
                            });
                            let switch_disabled = !self.win_space_maps_to_shift
                                && self
                                    .remap_actions
                                    .as_ref()
                                    .is_some_and(|r| !r.toggle_action.enabled || !r.is_ready());
                            ui.row()
                                .gap(6)
                                .items_center()
                                .disabled(switch_disabled)
                                .children(|ui| {
                                    ui.switch(
                                        &mut self.win_space_maps_to_shift,
                                        "Win + Space 触发一次 Shift",
                                    );
                                });
                        });

                        if let Some(remap) = self.remap_actions.clone() {
                            ui.separator();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                if remap.is_ready() {
                                    ui.badge(remap.state_badge_label())
                                        .success()
                                        .icon(IconName::Check);
                                } else if remap.needs_attention() {
                                    ui.badge(remap.state_badge_label())
                                        .warning()
                                        .icon(IconName::Warning);
                                } else {
                                    ui.badge(remap.state_badge_label()).icon(IconName::Info);
                                }
                                ui.column().w_fill().children(|ui| {
                                    ui.text(remap.maintenance_status_text(
                                        self.win_space_maps_to_shift,
                                    ))
                                    .text_sm()
                                    .muted()
                                    .w_fill();
                                });
                                if ui
                                    .button("检查状态")
                                    .icon(IconName::Refresh)
                                    .outline()
                                    .small()
                                    .disabled(!remap.verify_action.enabled)
                                    .tooltip(if remap.verify_action.enabled {
                                        "重新检查 Win+Space 辅助按键状态（只读）"
                                    } else {
                                        "当前系统暂不支持检查"
                                    })
                                    .clicked()
                                {
                                    self.pending_confirm = None;
                                    emit = Some(("ime-manager.remap.status".to_owned(), json!({})));
                                }
                            });
                        } else if let Some(task) = &self.task_info {
                            ui.separator();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                if task.installed {
                                    ui.badge("已就绪").success().icon(IconName::Check);
                                    ui.column().w_fill().children(|ui| {
                                        ui.text(if self.win_space_maps_to_shift {
                                            "Win+Space 辅助按键已就绪，可随时切换并点击「应用」。"
                                        } else {
                                            "Win+Space 辅助按键已就绪，开启后点击「应用」生效。"
                                        })
                                        .text_sm()
                                        .muted()
                                        .w_fill();
                                    });
                                } else {
                                    ui.badge("随更新维护").icon(IconName::Info);
                                    ui.column().w_fill().children(|ui| {
                                        ui.text(if self.win_space_maps_to_shift {
                                            "已勾选 Win+Space 偏好；辅助按键会在程序更新时自动配置，当前暂未生效。上方输入法与快捷键可直接使用。"
                                        } else {
                                            "Win+Space 辅助按键会在程序更新时自动配置，日常无需手动操作。上方输入法与快捷键可直接使用。"
                                        })
                                        .text_sm()
                                        .muted()
                                        .w_fill();
                                    });
                                }
                            });
                        }

                        if let Some(PendingConfirm::Rollback {
                            relative_path,
                            created_at,
                        }) = self.pending_confirm.clone()
                        {
                            let cmd_opt = self
                                .build_rollback_args(&relative_path)
                                .map(|args| ("ime-manager.rollback".to_owned(), args));
                            ui.column()
                                .w_fill()
                                .p(10)
                                .gap(6)
                                .bg(t.muted)
                                .border(1, t.accent)
                                .rounded_md()
                                .children(|ui| {
                                    ui.text("确认回滚输入法备份").font_semibold();
                                    ui.text(format!(
                                        "将恢复备份（{created_at}）中的输入法列表、默认项、快捷键及 Win+Space 开关，并在写入前再次备份当前状态。"
                                    ))
                                    .text_sm()
                                    .muted();
                                    ui.row().gap(8).items_center().children(|ui| {
                                        if ui
                                            .button("确认回滚")
                                            .primary()
                                            .small()
                                            .disabled(cmd_opt.is_none())
                                            .clicked()
                                            && let Some(cmd) = cmd_opt
                                        {
                                            self.pending_confirm = None;
                                            self.last_apply_notice = None;
                                            emit = Some(cmd);
                                        }
                                        if ui.button("取消").outline().small().clicked() {
                                            self.pending_confirm = None;
                                        }
                                    });
                                });
                        }

                        if let Some(backup) = self.last_backup.clone() {
                            ui.separator();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text(format!(
                                    "最近备份：{}（{} 项启用，默认 {}）",
                                    backup.created_at,
                                    backup.plan.enabled.len(),
                                    self.display_name(&backup.plan.default_tip)
                                ))
                                .text_sm()
                                .muted()
                                .truncate()
                                .tooltip(format!("备份文件：{}", backup.relative_path));
                                ui.spacer();
                                if ui
                                    .button("载入备份到草稿")
                                    .outline()
                                    .small()
                                    .tooltip("仅填入草稿，需手动点击「应用」才会写入系统")
                                    .clicked()
                                {
                                    self.load_backup_into_draft(&backup);
                                }
                                if ui
                                    .button("立即回滚")
                                    .outline()
                                    .small()
                                    .tooltip("经确认后按该备份回滚当前用户设置，并保留回滚前备份")
                                    .clicked()
                                {
                                    self.pending_confirm = Some(PendingConfirm::Rollback {
                                        relative_path: backup.relative_path.clone(),
                                        created_at: backup.created_at.clone(),
                                    });
                                }
                            });
                        }
                    });
            });
        });

        if emit.is_some() {
            self.awaiting_response = true;
            self.saw_busy = false;
        }
        emit
    }

    fn snapshot_command(&self) -> (String, Value) {
        (
            "ime-manager.snapshot".to_owned(),
            json!({
                "includeAllKeyboardLayouts": self.include_all_keyboard_layouts
            }),
        )
    }

    fn ingest_response(&mut self, envelope: &Value, snap_val: &Value, command: Option<&str>) {
        let was_awaiting = self.awaiting_response;
        self.awaiting_response = false;
        self.saw_busy = false;

        let is_dirty = self.is_dirty();
        if self.has_snapshot && is_dirty && !was_awaiting {
            self.external_change_notice = true;
            return;
        }

        self.last_snapshot_value = Some(snap_val.clone());
        self.has_snapshot = true;
        self.external_change_notice = false;
        self.platform = snap_val
            .get("platform")
            .and_then(Value::as_str)
            .unwrap_or("unsupported")
            .to_owned();

        self.catalog.clear();
        let mut enabled_tips = Vec::new();
        if let Some(items) = snap_val.get("enabled").and_then(Value::as_array) {
            for v in items {
                if let Some(item) = parse_catalog_item(v) {
                    enabled_tips.push(item.tip.clone());
                    self.catalog.insert(item.tip.to_ascii_uppercase(), item);
                }
            }
        }
        if let Some(items) = snap_val.get("available").and_then(Value::as_array) {
            for v in items {
                if let Some(item) = parse_catalog_item(v) {
                    self.catalog.insert(item.tip.to_ascii_uppercase(), item);
                }
            }
        }

        let mut default_tip = snap_val
            .get("defaultTipString")
            .and_then(Value::as_str)
            .and_then(|s| ParsedTipString::try_parse(s).map(|p| p.canonical))
            .unwrap_or_else(|| enabled_tips.first().cloned().unwrap_or_default());
        if !enabled_tips.is_empty()
            && !enabled_tips
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&default_tip))
        {
            default_tip = enabled_tips[0].clone();
        }

        let hotkeys = snap_val.get("hotkeys");
        let language_hotkey = hotkeys
            .and_then(|h| h.get("languageHotkey"))
            .and_then(Value::as_str)
            .and_then(UiHotkey::from_wire)
            .unwrap_or(UiHotkey::LeftAltShift);
        let layout_hotkey = hotkeys
            .and_then(|h| h.get("layoutHotkey"))
            .and_then(Value::as_str)
            .and_then(UiHotkey::from_wire)
            .unwrap_or(UiHotkey::CtrlShift);
        let win_space = snap_val
            .get("winSpaceMapsToShift")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        self.saved = SavedPlan {
            enabled: enabled_tips.clone(),
            default_tip,
            language_hotkey,
            layout_hotkey,
            win_space_maps_to_shift: win_space,
        };

        // Keep previously managed items still present in catalog visible after apply.
        let mut merged = Vec::new();
        let mut seen = HashSet::new();
        for tip in self
            .managed_order
            .iter()
            .chain(self.managed_rows.iter().map(|r| &r.tip))
            .chain(enabled_tips.iter())
        {
            if let Some(parsed) = ParsedTipString::try_parse(tip) {
                let key = parsed.canonical.to_ascii_uppercase();
                if self.catalog.contains_key(&key) && seen.insert(key) {
                    merged.push(parsed.canonical);
                }
            }
        }
        self.managed_order = merged;
        self.rebuild_rows_from_saved();

        self.conflicts = envelope
            .get("conflicts")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|c| {
                        c.get("kind").and_then(Value::as_str)
                            != Some("win-space-task-not-installed")
                    })
                    .filter_map(|c| {
                        Some(ConflictBanner {
                            severity: c
                                .get("severity")
                                .and_then(Value::as_str)
                                .unwrap_or("warning")
                                .to_owned(),
                            message: c.get("message")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        self.task_info = envelope.get("winSpaceTask").and_then(|t| {
            t.as_object().map(|_| TaskInfo {
                installed: t.get("installed").and_then(Value::as_bool).unwrap_or(false),
            })
        });

        if let Some(remap_val) = envelope.get("remapActions")
            && let Some(parsed) = parse_remap_action_status(remap_val)
        {
            self.last_remap_value = Some(remap_val.clone());
            self.remap_actions = Some(parsed);
        }

        if let Some(backup) = envelope.get("lastBackup").and_then(parse_backup_info) {
            self.last_backup = Some(backup);
        }

        if (command == Some("ime-manager.apply") || command == Some("ime-manager.rollback"))
            && let Some(diff) = envelope.get("diff")
        {
            let added = diff
                .get("added")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let removed = diff
                .get("removed")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            let default_changed = diff
                .get("defaultChanged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let backup_note = envelope
                .get("backupPath")
                .and_then(Value::as_str)
                .map(|p| format!("（备份：{p}）"))
                .unwrap_or_default();
            let verb = if command == Some("ime-manager.rollback") {
                "已回滚"
            } else {
                "已应用"
            };
            self.last_apply_notice = Some(format!(
                "{verb}：新增 {added}，移除 {removed}，默认{}{backup_note}",
                if default_changed { "已更新" } else { "未变" }
            ));
            self.add_panel_open = false;
            self.pending_confirm = None;
        }
    }

    fn ingest_remap_only(&mut self, envelope: &Value, remap_val: &Value, _command: Option<&str>) {
        self.awaiting_response = false;
        self.saw_busy = false;
        self.last_remap_value = Some(remap_val.clone());

        if let Some(task) = envelope.get("winSpaceTask").and_then(|t| {
            t.as_object().map(|_| TaskInfo {
                installed: t.get("installed").and_then(Value::as_bool).unwrap_or(false),
            })
        }) {
            self.task_info = Some(task);
        }

        if let Some(parsed) = parse_remap_action_status(remap_val) {
            self.remap_actions = Some(parsed);
            self.pending_confirm = None;
        }
    }

    fn build_rollback_args(&self, relative_path: &str) -> Option<Value> {
        if !self.has_snapshot || self.saved.enabled.is_empty() {
            return None;
        }
        Some(json!({
            "backupPath": relative_path,
            "restoreWinSpace": true,
            "expectedPlan": {
                "enabledTipStrings": self.saved.enabled,
                "defaultTipString": self.saved.default_tip,
                "hotkeys": {
                    "languageHotkey": self.saved.language_hotkey.wire(),
                    "layoutHotkey": self.saved.layout_hotkey.wire(),
                }
            },
            "expectedWinSpaceMapsToShift": self.saved.win_space_maps_to_shift,
            "includeAllKeyboardLayouts": self.include_all_keyboard_layouts,
        }))
    }

    fn rebuild_rows_from_saved(&mut self) {
        let enabled_set: HashSet<String> = self
            .saved
            .enabled
            .iter()
            .map(|t| t.to_ascii_uppercase())
            .collect();
        self.managed_rows = self
            .managed_order
            .iter()
            .map(|tip| ManagedRow {
                tip: tip.clone(),
                enabled: enabled_set.contains(&tip.to_ascii_uppercase()),
            })
            .collect();
        self.default_tip = self.saved.default_tip.clone();
        self.language_hotkey = self.saved.language_hotkey;
        self.layout_hotkey = self.saved.layout_hotkey;
        self.win_space_maps_to_shift = self.saved.win_space_maps_to_shift;
        self.selected_tip = self
            .managed_rows
            .iter()
            .find(|r| r.tip.eq_ignore_ascii_case(&self.default_tip))
            .or_else(|| self.managed_rows.first())
            .map(|r| r.tip.clone());
        self.draft_notice = None;
    }

    fn discard_draft(&mut self) {
        self.rebuild_rows_from_saved();
        self.draft_notice = Some("已放弃未应用的更改。".to_owned());
    }

    fn load_backup_into_draft(&mut self, backup: &BackupInfo) {
        let mut seen: HashSet<String> = self
            .managed_order
            .iter()
            .map(|t| t.to_ascii_uppercase())
            .collect();
        for tip in &backup.plan.enabled {
            let key = tip.to_ascii_uppercase();
            if self.catalog.contains_key(&key) && seen.insert(key) {
                self.managed_order.push(tip.clone());
            }
        }
        let backup_set: HashSet<String> = backup
            .plan
            .enabled
            .iter()
            .map(|t| t.to_ascii_uppercase())
            .collect();
        self.managed_rows = self
            .managed_order
            .iter()
            .map(|tip| ManagedRow {
                tip: tip.clone(),
                enabled: backup_set.contains(&tip.to_ascii_uppercase()),
            })
            .collect();
        self.default_tip = backup.plan.default_tip.clone();
        self.language_hotkey = backup.plan.language_hotkey;
        self.layout_hotkey = backup.plan.layout_hotkey;
        self.win_space_maps_to_shift = backup.plan.win_space_maps_to_shift;
        self.ensure_default_checked();
        self.draft_notice = Some("已将最近备份载入草稿，确认无误后点击「应用」。".to_owned());
    }

    fn draft_enabled_tips(&self) -> Vec<String> {
        self.managed_rows
            .iter()
            .filter(|r| r.enabled)
            .map(|r| r.tip.clone())
            .collect()
    }

    fn is_dirty(&self) -> bool {
        if !self.has_snapshot {
            return false;
        }
        let enabled = self.draft_enabled_tips();
        let order_or_set_diff = enabled.len() != self.saved.enabled.len()
            || enabled
                .iter()
                .zip(&self.saved.enabled)
                .any(|(a, b)| !a.eq_ignore_ascii_case(b));
        order_or_set_diff
            || !self.default_tip.eq_ignore_ascii_case(&self.saved.default_tip)
            || self.language_hotkey != self.saved.language_hotkey
            || self.layout_hotkey != self.saved.layout_hotkey
            || self.win_space_maps_to_shift != self.saved.win_space_maps_to_shift
    }

    fn validation_error(&self) -> Option<String> {
        let enabled = self.draft_enabled_tips();
        if enabled.is_empty() {
            return Some("至少保留一种输入法，避免系统无法输入。".to_owned());
        }
        if enabled.len() > MAX_ENABLED_COUNT {
            return Some(format!("最多启用 {MAX_ENABLED_COUNT} 种输入法。"));
        }
        if !enabled
            .iter()
            .any(|tip| tip.eq_ignore_ascii_case(&self.default_tip))
        {
            return Some("默认输入法必须位于已启用列表中。".to_owned());
        }
        None
    }

    fn active_conflicts(&self) -> Vec<ConflictBanner> {
        let mut out = if self.is_dirty() {
            Vec::new()
        } else {
            self.conflicts.clone()
        };
        if self.language_hotkey != UiHotkey::NotAssigned
            && self.language_hotkey == self.layout_hotkey
        {
            let msg = format!(
                "语言切换和布局切换均绑定为「{}」，可能导致切换冲突。",
                self.language_hotkey.label()
            );
            if !out.iter().any(|c| c.message == msg) {
                out.push(ConflictBanner {
                    severity: "warning".to_owned(),
                    message: msg,
                });
            }
        }
        out
    }

    fn build_apply_args(&self) -> Option<Value> {
        let enabled = self.draft_enabled_tips();
        if enabled.is_empty() || self.validation_error().is_some() {
            return None;
        }
        Some(json!({
            "expectedPlan": {
                "enabledTipStrings": self.saved.enabled,
                "defaultTipString": self.saved.default_tip,
                "hotkeys": {
                    "languageHotkey": self.saved.language_hotkey.wire(),
                    "layoutHotkey": self.saved.layout_hotkey.wire(),
                }
            },
            "expectedWinSpaceMapsToShift": self.saved.win_space_maps_to_shift,
            "enabledTipStrings": enabled,
            "defaultTipString": self.default_tip,
            "languageHotkey": self.language_hotkey.wire(),
            "layoutHotkey": self.layout_hotkey.wire(),
            "winSpaceMapsToShift": self.win_space_maps_to_shift,
            "includeAllKeyboardLayouts": self.include_all_keyboard_layouts,
        }))
    }

    fn selected_index(&self) -> Option<usize> {
        let sel = self.selected_tip.as_deref()?;
        self.managed_rows
            .iter()
            .position(|r| r.tip.eq_ignore_ascii_case(sel))
    }

    fn move_selected(&mut self, offset: isize) {
        let Some(index) = self.selected_index() else {
            return;
        };
        let target = index as isize + offset;
        if target < 0 || target >= self.managed_rows.len() as isize {
            return;
        }
        let row = self.managed_rows.remove(index);
        self.managed_rows.insert(target as usize, row);
        self.sync_managed_order();
    }

    fn sync_managed_order(&mut self) {
        self.managed_order = self.managed_rows.iter().map(|r| r.tip.clone()).collect();
    }

    fn set_selected_default(&mut self) {
        let Some(index) = self.selected_index() else {
            return;
        };
        self.managed_rows[index].enabled = true;
        self.default_tip = self.managed_rows[index].tip.clone();
    }

    fn set_all_enabled(&mut self, enabled: bool) {
        for row in &mut self.managed_rows {
            row.enabled = enabled;
        }
        self.ensure_default_checked();
    }

    fn invert_selection(&mut self) {
        for row in &mut self.managed_rows {
            row.enabled = !row.enabled;
        }
        self.ensure_default_checked();
    }

    fn ensure_default_checked(&mut self) {
        if self
            .managed_rows
            .iter()
            .any(|r| r.enabled && r.tip.eq_ignore_ascii_case(&self.default_tip))
        {
            return;
        }
        if let Some(first) = self.managed_rows.iter().find(|r| r.enabled) {
            self.default_tip = first.tip.clone();
        }
    }

    fn add_managed_tip(&mut self, tip: String) {
        if self
            .managed_rows
            .iter()
            .any(|r| r.tip.eq_ignore_ascii_case(&tip))
        {
            return;
        }
        let was_empty = self.managed_rows.is_empty();
        self.managed_rows.push(ManagedRow {
            tip: tip.clone(),
            enabled: true,
        });
        self.managed_order.push(tip.clone());
        if was_empty {
            self.default_tip = tip.clone();
        }
        self.selected_tip = Some(tip);
        self.add_panel_open = false;
    }

    fn filtered_available(&self) -> Vec<CatalogItem> {
        let listed: HashSet<String> = self
            .managed_rows
            .iter()
            .map(|r| r.tip.to_ascii_uppercase())
            .collect();
        let filter = self.filter_text.trim().to_lowercase();
        let mut items: Vec<CatalogItem> = self
            .catalog
            .values()
            .filter(|item| !listed.contains(&item.tip.to_ascii_uppercase()))
            .filter(|item| item.matches(&filter))
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            a.language_name
                .to_lowercase()
                .cmp(&b.language_name.to_lowercase())
                .then_with(|| a.display_name.to_lowercase().cmp(&b.display_name.to_lowercase()))
        });
        items
    }

    fn display_name(&self, tip: &str) -> String {
        if tip.is_empty() {
            return "无".to_owned();
        }
        self.catalog
            .get(&tip.to_ascii_uppercase())
            .map(|item| item.display_name.clone())
            .unwrap_or_else(|| tip.to_owned())
    }
}

fn render_available_rows(ui: &mut Ui<'_>, available: &[CatalogItem]) -> Option<String> {
    let mut to_add = None;
    for item in available {
        ui.key(item.tip.as_str(), |ui| {
            ui.row()
                .w_fill()
                .px(8)
                .py(5)
                .gap(8)
                .items_center()
                .bordered()
                .rounded_sm()
                .children(|ui| {
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(item.summary())
                            .text_sm()
                            .font_medium()
                            .truncate();
                        ui.text(format!("{} · {}", item.kind_label, item.tip))
                            .text_sm()
                            .mono()
                            .muted()
                            .truncate();
                    });
                    if ui.button("加入列表").outline().small().clicked() {
                        to_add = Some(item.tip.clone());
                    }
                });
        });
    }
    to_add
}

fn parse_catalog_item(value: &Value) -> Option<CatalogItem> {
    let raw_tip = value.get("tipString")?.as_str()?;
    let tip = ParsedTipString::try_parse(raw_tip)?.canonical;
    let language_name = value
        .get("languageName")
        .and_then(Value::as_str)
        .unwrap_or("未知语言")
        .to_owned();
    let display_name = value
        .get("displayName")
        .and_then(Value::as_str)
        .unwrap_or(&tip)
        .to_owned();
    let kind_label = value
        .get("kindLabel")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if value.get("kind").and_then(Value::as_str) == Some("text-service") {
                "输入法".to_owned()
            } else {
                "键盘布局".to_owned()
            }
        });
    Some(CatalogItem {
        tip,
        language_name,
        display_name,
        kind_label,
    })
}

fn parse_backup_info(value: &Value) -> Option<BackupInfo> {
    let created_at = value.get("createdAt")?.as_str()?.to_owned();
    let relative_path = value.get("relativePath")?.as_str()?.to_owned();
    let plan = value.get("plan")?;
    let enabled: Vec<String> = plan
        .get("enabledTipStrings")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|s| ParsedTipString::try_parse(s).map(|p| p.canonical))
        .collect();
    if enabled.is_empty() {
        return None;
    }
    let default_tip = plan
        .get("defaultTipString")
        .and_then(Value::as_str)
        .and_then(|s| ParsedTipString::try_parse(s).map(|p| p.canonical))
        .unwrap_or_else(|| enabled[0].clone());
    let hotkeys = plan.get("hotkeys");
    let language_hotkey = hotkeys
        .and_then(|h| h.get("languageHotkey"))
        .and_then(Value::as_str)
        .and_then(UiHotkey::from_wire)
        .unwrap_or(UiHotkey::LeftAltShift);
    let layout_hotkey = hotkeys
        .and_then(|h| h.get("layoutHotkey"))
        .and_then(Value::as_str)
        .and_then(UiHotkey::from_wire)
        .unwrap_or(UiHotkey::CtrlShift);
    let win_space_maps_to_shift = value
        .get("winSpaceMapsToShift")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(BackupInfo {
        created_at,
        relative_path,
        plan: SavedPlan {
            enabled,
            default_tip,
            language_hotkey,
            layout_hotkey,
            win_space_maps_to_shift,
        },
    })
}

fn parse_action_gate(value: Option<&Value>) -> ActionGate {
    let Some(obj) = value.and_then(Value::as_object) else {
        return ActionGate { enabled: false };
    };
    ActionGate {
        enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn parse_remap_action_status(value: &Value) -> Option<RemapActionUiState> {
    let obj = value.as_object()?;
    let state = obj.get("state")?.as_str()?.to_owned();
    Some(RemapActionUiState {
        state,
        installed: obj.get("installed").and_then(Value::as_bool).unwrap_or(false),
        toggle_action: parse_action_gate(obj.get("toggleAction")),
        verify_action: parse_action_gate(obj.get("verifyAction")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpui::accesskit::{Action, ActionRequest, Role, TreeId};
    use cpui::{Context, Offscreen, Theme};

    const EN_US: &str = "0409:00000409";
    const MS_PINYIN: &str =
        "0804:{A028AE76-01B1-46C2-99C4-ACD9858AE02F}{B5FE1F02-D5F2-4445-9C03-C568F23C99A1}";

    const FORBIDDEN_TERMS: &[&str] = &[
        "安装",
        "未安装",
        "缺少",
        "缺失",
        "未检测到",
        "未注册",
        "注册任务",
        "迁移",
        "卸载",
        "uac",
        "管理员",
        "提权",
        "授权",
        "审批",
        "批准",
        "受保护",
        "宿主",
        "mpt-broker",
        "mpt-remap",
        "mypowertools.inputremaphost",
        "mypowertools.elevatedbroker",
        ".net",
        "broker",
        "操作已禁用",
    ];

    struct Harness {
        page: Page,
        snapshot: Value,
        emitted: Option<(String, Value)>,
    }

    impl cpui::App for Harness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            // CPUI runs another build pass after an accessibility click; keep the emitted command.
            if let Some(cmd) = self.page.show(ui, &self.snapshot) {
                self.emitted = Some(cmd);
            }
        }
    }

    fn base_snapshot(
        win_space_on: bool,
        task_installed: bool,
        remap_actions: Option<Value>,
    ) -> Value {
        let mut envelope = json!({
            "snapshot": {
                "platform": "windows",
                "enabled": [
                    {
                        "tipString": MS_PINYIN,
                        "languageName": "中文(简体)",
                        "displayName": "微软拼音",
                        "kind": "text-service",
                        "kindLabel": "输入法"
                    },
                    {
                        "tipString": EN_US,
                        "languageName": "英语(美国)",
                        "displayName": "美式键盘",
                        "kind": "keyboard-layout",
                        "kindLabel": "键盘布局"
                    }
                ],
                "available": [],
                "defaultTipString": MS_PINYIN,
                "hotkeys": {
                    "languageHotkey": "ctrl-shift",
                    "layoutHotkey": "ctrl-shift"
                },
                "winSpaceMapsToShift": win_space_on
            },
            "conflicts": [
                {
                    "kind": "hotkey-duplicate",
                    "severity": "warning",
                    "message": "语言切换和布局切换均绑定为「Ctrl + Shift」，可能导致切换冲突。"
                },
                {
                    "kind": "win-space-task-not-installed",
                    "severity": "warning",
                    "message": "已开启 Win+Space 映射为 Shift，但尚未检测到受保护重映射任务注册。"
                }
            ],
            "winSpaceTask": {
                "taskName": "\\MyPowerTools WinSpace Shift",
                "installed": task_installed,
                "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe"
            }
        });
        if let Some(remap) = remap_actions {
            envelope["remapActions"] = remap;
        }
        envelope
    }

    fn remap_payload(state: &str, installed: bool, toggle_enabled: bool) -> Value {
        json!({
            "state": state,
            "installed": installed,
            "migrationRequired": state == "migration-required",
            "statePresent": installed || state == "stale-state",
            "remapAvailable": installed,
            "brokerAvailable": installed,
            "legacyRemapDetected": state == "legacy-remap-only" || state == "migration-required",
            "legacyBrokerDetected": state == "legacy-broker-only",
            "remapExecutable": if installed { Value::String("C:\\Apps\\mpt-remap.exe".to_owned()) } else { Value::Null },
            "brokerExecutable": if installed { Value::String("C:\\Apps\\mpt-broker.exe".to_owned()) } else { Value::Null },
            "protectedHostPath": "C:\\Program Files\\MyPowerTools\\InputRemap\\MyPowerTools.InputRemapHost.exe",
            "installAction": { "enabled": true, "reasonCode": "install-needed", "reason": "请通过 mpt-broker.exe 请求 UAC 注册任务" },
            "migrateAction": { "enabled": true, "reasonCode": "migration-required", "reason": "需要迁移旧版 .NET 宿主 MyPowerTools.InputRemapHost.exe" },
            "uninstallAction": { "enabled": true, "reasonCode": "ready", "reason": "通过 mpt-broker.exe 请求 UAC 卸载任务" },
            "toggleAction": { "enabled": toggle_enabled, "reasonCode": "task-not-installed", "reason": "启用前请通过 mpt-broker.exe 注册受保护任务。" },
            "verifyAction": { "enabled": true },
            "summary": "缺少 mpt-remap.exe 与 mpt-broker.exe，仅检测到旧版 .NET Broker (MyPowerTools.ElevatedBroker.exe)，请管理员授权 UAC 安装或迁移。"
        })
    }

    fn collect_node_texts(tree: &cpui::accesskit::TreeUpdate) -> Vec<String> {
        let mut texts = Vec::new();
        for (_, node) in &tree.nodes {
            if let Some(label) = node.label() {
                texts.push(label.to_owned());
            }
            if let Some(value) = node.value() {
                texts.push(value.to_owned());
            }
            if let Some(desc) = node.description() {
                texts.push(desc.to_owned());
            }
        }
        texts
    }

    fn assert_no_forbidden_terms(texts: &[String], context: &str) {
        for text in texts {
            let lower = text.to_lowercase();
            for term in FORBIDDEN_TERMS {
                assert!(
                    !lower.contains(term),
                    "context={context}: forbidden term {term:?} leaked in UI text {text:?}"
                );
            }
        }
    }

    fn assert_no_privileged_command(emitted: &Option<(String, Value)>, context: &str) {
        if let Some((cmd, _)) = emitted {
            assert!(
                !matches!(
                    cmd.as_str(),
                    "ime-manager.remap.install"
                        | "ime-manager.remap.migrate"
                        | "ime-manager.remap.uninstall"
                ),
                "context={context}: unexpected privileged command emitted: {cmd}"
            );
        }
    }

    #[test]
    fn ime_page_has_no_install_or_uac_prompt() {
        let states = [
            ("not-installed", false, false, "随更新维护"),
            ("migration-required", true, false, "随更新刷新"),
            ("stale-state", false, false, "随更新刷新"),
            ("remap-missing", false, false, "随更新维护"),
            ("legacy-remap-only", false, false, "随更新维护"),
            ("broker-missing", false, false, "随更新维护"),
            ("legacy-broker-only", false, false, "随更新维护"),
            ("untrusted-host", false, false, "待修复校验"),
            ("installed-rust", false, true, "随更新刷新"),
            ("installed-rust", true, true, "已就绪"),
            ("unsupported", false, false, "仅支持 Windows"),
        ];

        for (state, installed, toggle_enabled, expected_badge) in states {
            let parsed =
                parse_remap_action_status(&remap_payload(state, installed, toggle_enabled))
                    .expect("parse remap status");
            assert_eq!(parsed.state_badge_label(), expected_badge, "state={state}");
            assert_eq!(
                parsed.is_ready(),
                installed && state == "installed-rust",
                "state={state}"
            );
            assert_eq!(
                parsed.needs_attention(),
                state == "untrusted-host",
                "state={state}"
            );
            for win_space_on in [false, true] {
                let text = parsed.maintenance_status_text(win_space_on);
                assert_no_forbidden_terms(
                    &[parsed.state_badge_label().to_owned(), text.to_owned()],
                    state,
                );
                if win_space_on && !parsed.is_ready() && state != "untrusted-host" && state != "unsupported" {
                    assert!(
                        text.contains("暂未生效"),
                        "state={state}: must honestly report inactive state, got {text:?}"
                    );
                }
            }
        }

        // Verify stale remap responses never surface install/migrate/uninstall wording.
        let mut stale_page = Page::default();
        stale_page.ingest_response(
            &base_snapshot(
                true,
                false,
                Some(remap_payload("not-installed", false, false)),
            ),
            &base_snapshot(true, false, None)["snapshot"],
            Some("ime-manager.snapshot"),
        );
        assert!(
            stale_page
                .conflicts
                .iter()
                .all(|c| !c.message.contains("受保护") && !c.message.contains("注册"))
        );
        assert_eq!(stale_page.conflicts.len(), 1);
        for cmd in [
            "ime-manager.remap.install",
            "ime-manager.remap.migrate",
            "ime-manager.remap.uninstall",
        ] {
            stale_page.ingest_remap_only(
                &json!({ "winSpaceTask": { "installed": false } }),
                &remap_payload("not-installed", false, false),
                Some(cmd),
            );
            assert_eq!(stale_page.last_apply_notice, None);
        }

        // Render every user-visible state via CPUI offscreen and inspect accessibility tree.
        let mut target = Offscreen::new(960.0, 1200.0, 1.0).expect("create offscreen target");
        let scenarios = [
            (
                "not-installed-off",
                base_snapshot(
                    false,
                    false,
                    Some(remap_payload("not-installed", false, false)),
                ),
                true,
                true,
            ),
            (
                "not-installed-saved-on",
                base_snapshot(
                    true,
                    false,
                    Some(remap_payload("not-installed", false, false)),
                ),
                false,
                false,
            ),
            (
                "migration-required",
                base_snapshot(
                    false,
                    true,
                    Some(remap_payload("migration-required", true, false)),
                ),
                true,
                false,
            ),
            (
                "untrusted-host",
                base_snapshot(
                    false,
                    false,
                    Some(remap_payload("untrusted-host", false, false)),
                ),
                true,
                false,
            ),
            (
                "installed-ready",
                base_snapshot(
                    false,
                    true,
                    Some(remap_payload("installed-rust", true, true)),
                ),
                false,
                false,
            ),
            (
                "task-fallback-on",
                base_snapshot(true, false, None),
                false,
                false,
            ),
        ];

        for (label, snapshot, expect_switch_disabled, check_local_apply) in scenarios {
            let mut ctx = Context::new(Theme::light());
            let mut harness = Harness {
                page: Page::default(),
                snapshot,
                emitted: None,
            };
            ctx.frame(&mut target, &mut harness);
            assert_no_privileged_command(&harness.emitted, label);

            let tree = ctx.accessibility();
            let texts = collect_node_texts(&tree);
            assert_no_forbidden_terms(&texts, label);

            assert!(
                texts.iter().any(|t| t.contains("微软拼音")),
                "{label}: detected input method should be prioritized and visible"
            );
            assert!(
                texts.iter().any(|t| t.contains("美式键盘")),
                "{label}: second detected input method should be visible"
            );
            assert!(
                texts.iter().any(|t| t.contains("语言切换和布局切换均绑定为")),
                "{label}: real hotkey conflict should remain visible"
            );

            let switch_node = tree
                .nodes
                .iter()
                .find(|(_, node)| {
                    node.role() == Role::Switch
                        && node.label() == Some("Win + Space 触发一次 Shift")
                })
                .map(|(_, node)| node)
                .expect("Win+Space switch present");
            assert_eq!(
                switch_node.is_disabled(),
                expect_switch_disabled,
                "{label}: unexpected Win+Space switch disabled state"
            );

            if label == "not-installed-saved-on" || label == "task-fallback-on" {
                assert!(
                    texts.iter().any(|t| t.contains("暂未生效")),
                    "{label}: must honestly note helper is not yet active"
                );
            }
            if label == "installed-ready" {
                assert!(
                    texts.iter().any(|t| t == "已就绪"),
                    "{label}: ready state should display 已就绪 badge"
                );
            }
            if label == "untrusted-host" {
                assert!(
                    texts.iter().any(|t| t == "待修复校验"),
                    "{label}: untrusted host should display 待修复校验 badge"
                );
            }

            if check_local_apply {
                // Read-only status button emits ime-manager.remap.status without UAC.
                let (check_id, _) = tree
                    .nodes
                    .iter()
                    .find(|(_, node)| node.role() == Role::Button && node.label() == Some("检查状态"))
                    .expect("检查状态 button present");
                assert!(ctx.accessibility_action(ActionRequest {
                    action: Action::Click,
                    target_tree: TreeId::ROOT,
                    target_node: *check_id,
                    data: None,
                }));
                harness.emitted = None;
                ctx.frame(&mut target, &mut harness);
                assert_eq!(
                    harness.emitted.as_ref().map(|(c, _)| c.as_str()),
                    Some("ime-manager.remap.status")
                );

                // Local language mapping selection and apply remain fully usable.
                harness.page.selected_tip = Some(EN_US.to_owned());
                harness.page.set_selected_default();
                let args = harness
                    .page
                    .build_apply_args()
                    .expect("local mapping apply args available");
                assert_eq!(args["defaultTipString"], EN_US);
                assert_eq!(args["winSpaceMapsToShift"], false);
                ctx.frame(&mut target, &mut harness);
                let after = ctx.accessibility();
                let apply_btn = after
                    .nodes
                    .iter()
                    .find(|(_, node)| node.role() == Role::Button && node.label() == Some("应用"))
                    .map(|(_, node)| node)
                    .expect("应用 button present");
                assert!(!apply_btn.is_disabled(), "应用 button must be enabled for local mapping edits");
            }
        }

        // Confirm user-data rollback consent dialog remains intact and free of install/UAC prompts.
        let mut ctx = Context::new(Theme::light());
        let mut rollback_harness = Harness {
            page: Page::default(),
            snapshot: base_snapshot(
                false,
                false,
                Some(remap_payload("not-installed", false, false)),
            ),
            emitted: None,
        };
        rollback_harness.page.pending_confirm = Some(PendingConfirm::Rollback {
            relative_path: "state/tools/ime-manager/backups/latest.json".to_owned(),
            created_at: "2026-12-26T00:00:00.000Z".to_owned(),
        });
        ctx.frame(&mut target, &mut rollback_harness);
        let rollback_texts = collect_node_texts(&ctx.accessibility());
        assert_no_forbidden_terms(&rollback_texts, "rollback-confirm");
        assert!(rollback_texts.iter().any(|t| t == "确认回滚输入法备份"));
        assert!(rollback_texts.iter().any(|t| t == "确认回滚"));
        assert!(rollback_texts.iter().any(|t| t == "取消"));
    }
}
