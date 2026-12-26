//! Settings and app category override panel inside the native CPUI page.

use cpui::{IconName, Ui};
use serde_json::{Value, json};

use super::format::category_display_name;

const SOUND_OPTIONS: [(&str, &str); 5] = [
    ("Asterisk", "清脆提示音"),
    ("Exclamation", "提醒音"),
    ("Hand", "警告音"),
    ("Question", "询问音"),
    ("Default", "系统默认"),
];

const CATEGORY_OPTIONS: [(&str, &str); 7] = [
    ("development", "开发"),
    ("browser", "浏览器"),
    ("office", "办公"),
    ("design", "设计"),
    ("social", "社交"),
    ("media", "影音"),
    ("other", "其他"),
];

#[derive(Debug, Clone)]
pub struct SettingsDraft {
    pub remind_interval_minutes: f64,
    pub rest_duration_seconds: i64,
    pub fatigue_from_keyboard: bool,
    pub fatigue_from_mouse: bool,
    pub fatigue_from_app: bool,
    pub sound_enabled: bool,
    pub sound_volume: f64,
    pub sound_name: String,
    pub privacy_mode: bool,
    pub track_sample_distance: f64,
    pub app_heartbeat_seconds: f64,
    pub remind_after_resume: bool,
    pub launch_at_login: bool,
    pub data_retention_days: i64,
    pub capture_enabled: bool,
    pub category_overrides: Vec<(String, String)>,
    pub dirty: bool,
    pub pending_save: bool,
}

impl Default for SettingsDraft {
    fn default() -> Self {
        Self {
            remind_interval_minutes: 20.0,
            rest_duration_seconds: 300,
            fatigue_from_keyboard: true,
            fatigue_from_mouse: true,
            fatigue_from_app: false,
            sound_enabled: true,
            sound_volume: 0.8,
            sound_name: "Asterisk".to_string(),
            privacy_mode: false,
            track_sample_distance: 30.0,
            app_heartbeat_seconds: 30.0,
            remind_after_resume: false,
            launch_at_login: false,
            data_retention_days: 365,
            capture_enabled: true,
            category_overrides: Vec::new(),
            dirty: false,
            pending_save: false,
        }
    }
}

impl SettingsDraft {
    pub fn load_from_value(&mut self, value: &Value) {
        let Some(obj) = value.as_object() else {
            return;
        };
        if let Some(v) = obj.get("remindIntervalMinutes").and_then(Value::as_f64) {
            self.remind_interval_minutes = v;
        }
        if let Some(v) = obj.get("restDurationSeconds").and_then(Value::as_i64) {
            self.rest_duration_seconds = v;
        } else if let Some(v) = obj.get("restDurationSeconds").and_then(Value::as_f64) {
            self.rest_duration_seconds = v.round() as i64;
        }
        if let Some(v) = obj.get("fatigueFromKeyboard").and_then(Value::as_bool) {
            self.fatigue_from_keyboard = v;
        }
        if let Some(v) = obj.get("fatigueFromMouse").and_then(Value::as_bool) {
            self.fatigue_from_mouse = v;
        }
        if let Some(v) = obj.get("fatigueFromApp").and_then(Value::as_bool) {
            self.fatigue_from_app = v;
        }
        if let Some(v) = obj.get("soundEnabled").and_then(Value::as_bool) {
            self.sound_enabled = v;
        }
        if let Some(v) = obj.get("soundVolume").and_then(Value::as_f64) {
            self.sound_volume = v;
        }
        if let Some(v) = obj.get("soundName").and_then(Value::as_str) {
            self.sound_name = v.to_string();
        }
        if let Some(v) = obj.get("privacyMode").and_then(Value::as_bool) {
            self.privacy_mode = v;
        }
        if let Some(v) = obj.get("trackSampleDistance").and_then(Value::as_f64) {
            self.track_sample_distance = v;
        }
        if let Some(v) = obj.get("appHeartbeatSeconds").and_then(Value::as_f64) {
            self.app_heartbeat_seconds = v;
        }
        if let Some(v) = obj.get("remindAfterResume").and_then(Value::as_bool) {
            self.remind_after_resume = v;
        }
        if let Some(v) = obj.get("launchAtLogin").and_then(Value::as_bool) {
            self.launch_at_login = v;
        }
        if let Some(v) = obj.get("dataRetentionDays").and_then(Value::as_i64) {
            self.data_retention_days = v;
        }
        if let Some(v) = obj.get("captureEnabled").and_then(Value::as_bool) {
            self.capture_enabled = v;
        }
        if let Some(map) = obj.get("categoryOverrides").and_then(Value::as_object) {
            self.category_overrides = map
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect();
            self.category_overrides.sort_by(|a, b| a.0.cmp(&b.0));
        }
        self.dirty = false;
        self.pending_save = false;
    }

    pub fn to_patch_json(&self) -> Value {
        json!({
            "values": {
                "remindIntervalMinutes": self.remind_interval_minutes.clamp(5.0, 120.0),
                "restDurationSeconds": self.rest_duration_seconds.clamp(10, 7200),
                "fatigueFromKeyboard": self.fatigue_from_keyboard,
                "fatigueFromMouse": self.fatigue_from_mouse,
                "fatigueFromApp": self.fatigue_from_app,
                "soundEnabled": self.sound_enabled,
                "soundVolume": self.sound_volume.clamp(0.0, 1.0),
                "soundName": self.sound_name,
                "privacyMode": self.privacy_mode,
                "trackSampleDistance": self.track_sample_distance.clamp(5.0, 200.0),
                "appHeartbeatSeconds": self.app_heartbeat_seconds.clamp(5.0, 120.0),
                "remindAfterResume": self.remind_after_resume,
                "launchAtLogin": self.launch_at_login,
                "dataRetentionDays": self.data_retention_days.clamp(1, 36500),
                "captureEnabled": self.capture_enabled,
            }
        })
    }
}

pub fn show_settings_panel(
    ui: &mut Ui<'_>,
    draft: &mut SettingsDraft,
    override_bundle: &mut String,
    override_category: &mut &'static str,
    busy: bool,
) -> Option<(String, Value)> {
    let mut emitted: Option<(String, Value)> = None;

    ui.column().w_fill().gap(12).children(|ui| {
        ui.card().children(|ui| {
            ui.text("记录与隐私").font_semibold();
            if ui
                .switch(
                    &mut draft.capture_enabled,
                    "开启后台键鼠与软件使用统计",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .switch(
                    &mut draft.privacy_mode,
                    "隐私模式（只统计按键次数，不记录具体打字内容和窗口标题）",
                )
                .changed()
            {
                draft.dirty = true;
            }
            if ui
                .switch(&mut draft.launch_at_login, "开机自动启动")
                .changed()
            {
                draft.dirty = true;
            }
            ui.row().w_fill().gap(16).flex_wrap().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("鼠标轨迹记录灵敏度 (像素)").text_sm().muted();
                    if ui
                        .number_input(&mut draft.track_sample_distance, 5.0..=200.0)
                        .step(5.0)
                        .decimals(0)
                        .small()
                        .w(96)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                });
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("软件切换检测间隔 (秒)").text_sm().muted();
                    if ui
                        .number_input(&mut draft.app_heartbeat_seconds, 5.0..=120.0)
                        .step(5.0)
                        .decimals(0)
                        .small()
                        .w(96)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                });
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("数据保留天数").text_sm().muted();
                    if ui
                        .number_input(&mut draft.data_retention_days, 1..=36500)
                        .step(30)
                        .small()
                        .w(104)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                });
            });
        });

        ui.card().children(|ui| {
            ui.text("疲劳与休息提醒").font_semibold();
            ui.row().w_fill().gap(16).flex_wrap().children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("提醒间隔 (分钟)").text_sm().muted();
                    if ui
                        .number_input(&mut draft.remind_interval_minutes, 5.0..=120.0)
                        .step(5.0)
                        .decimals(0)
                        .small()
                        .w(96)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                });
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("休息时长 (秒)").text_sm().muted();
                    if ui
                        .number_input(&mut draft.rest_duration_seconds, 10..=7200)
                        .step(30)
                        .small()
                        .w(104)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                });
            });
            ui.row().w_fill().gap(16).flex_wrap().children(|ui| {
                if ui
                    .switch(&mut draft.fatigue_from_keyboard, "键盘计入疲劳")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .switch(&mut draft.fatigue_from_mouse, "鼠标计入疲劳")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .switch(&mut draft.fatigue_from_app, "软件活跃时计入疲劳（静置不提醒）")
                    .changed()
                {
                    draft.dirty = true;
                }
                if ui
                    .switch(&mut draft.remind_after_resume, "唤醒后重新计时")
                    .changed()
                {
                    draft.dirty = true;
                }
            });
        });

        ui.card().children(|ui| {
            ui.text("提示音").font_semibold();
            ui.row().w_fill().gap(16).flex_wrap().items_center().children(|ui| {
                if ui
                    .switch(&mut draft.sound_enabled, "休息结束提示音")
                    .changed()
                {
                    draft.dirty = true;
                }
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("音量").text_sm().muted();
                    if ui
                        .slider(&mut draft.sound_volume, 0.0..=1.0)
                        .step(0.05)
                        .w(140)
                        .changed()
                    {
                        draft.dirty = true;
                    }
                    ui.text(format!("{:.0}%", draft.sound_volume * 100.0))
                        .text_sm()
                        .tabular_nums(true)
                        .muted();
                });
                let mut current_sound = SOUND_OPTIONS
                    .iter()
                    .find(|(id, _)| id.eq_ignore_ascii_case(&draft.sound_name))
                    .map(|(id, _)| *id)
                    .unwrap_or("Asterisk");
                if ui
                    .select(&mut current_sound, &SOUND_OPTIONS)
                    .small()
                    .w(180)
                    .changed()
                {
                    draft.sound_name = current_sound.to_string();
                    draft.dirty = true;
                }
            });
        });

        ui.row().w_fill().gap(8).justify_end().children(|ui| {
            if draft.pending_save {
                ui.badge("正在保存…").primary();
            } else if draft.dirty {
                ui.badge("有未保存修改").warning();
            }
            if ui
                .button("重新读取设置")
                .small()
                .outline()
                .disabled(busy)
                .clicked()
            {
                draft.dirty = false;
                draft.pending_save = false;
                emitted = Some(("input-monitor.settings.get".to_string(), json!({})));
            }
            if ui
                .button("保存设置")
                .small()
                .primary()
                .icon(IconName::Check)
                .disabled(busy)
                .clicked()
            {
                draft.pending_save = true;
                emitted = Some((
                    "input-monitor.settings.apply".to_string(),
                    draft.to_patch_json(),
                ));
            }
        });

        ui.card().children(|ui| {
            ui.text("自定义软件分类").font_semibold();
            ui.row().w_fill().gap(8).flex_wrap().items_center().children(|ui| {
                ui.text_input(override_bundle)
                    .placeholder("程序名称，如 notepad.exe")
                    .small()
                    .w(240);
                ui.select(override_category, &CATEGORY_OPTIONS)
                    .small()
                    .w(110);
                let can_save = !override_bundle.trim().is_empty() && !busy;
                if ui
                    .button("应用分类")
                    .small()
                    .primary()
                    .disabled(!can_save)
                    .clicked()
                {
                    let bundle = override_bundle.trim().to_string();
                    let cat = *override_category;
                    emitted = Some((
                        "input-monitor.set-category".to_string(),
                        json!({
                            "bundleId": bundle,
                            "category": cat,
                        }),
                    ));
                }
            });
            if draft.category_overrides.is_empty() {
                ui.text("暂无自定义分类，当前按系统默认自动归类。")
                    .text_sm()
                    .muted();
            } else {
                for (bundle, cat) in &draft.category_overrides {
                    ui.key(bundle, |ui| {
                        ui.row().w_fill().gap(8).items_center().py(2).children(|ui| {
                            ui.text(bundle).text_sm().mono().w_fill();
                            ui.badge(category_display_name(cat));
                            if ui
                                .button("恢复默认")
                                .small()
                                .outline()
                                .disabled(busy)
                                .clicked()
                            {
                                emitted = Some((
                                    "input-monitor.set-category".to_string(),
                                    json!({
                                        "bundleId": bundle,
                                        "remove": true,
                                    }),
                                ));
                            }
                        });
                    });
                }
            }
        });
    });

    emitted
}
