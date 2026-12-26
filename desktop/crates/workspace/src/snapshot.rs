use std::collections::HashSet;

use cpui::{IconName, Tone};
use serde_json::Value;

const READ_STATE_PREFIX: &str = "\u{1f}mpt-read:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolReadState {
    Unchecked,
    Loading,
    Ready,
    Action,
    Retry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) category: String,
    pub(crate) state: String,
    pub(crate) favorite: bool,
    pub(crate) enabled: Option<bool>,
    pub(crate) icon: Option<String>,
}

impl ToolEntry {
    /// Returns whether the tool is enabled (`true` when the optional field is omitted).
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TaskEntry {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) progress: f64,
    pub(crate) state: String,
    pub(crate) cancellable: Option<bool>,
}

impl TaskEntry {
    /// Uses explicit `tasks[].cancellable` when supplied; otherwise derives from task state.
    pub(crate) fn is_cancellable(&self) -> bool {
        self.cancellable
            .unwrap_or_else(|| task_status(&self.state).cancellable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AlertEntry {
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) tool: String,
    pub(crate) level: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActivityEntry {
    pub(crate) title: String,
    pub(crate) time: String,
    pub(crate) tool: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SnapshotView {
    pub(crate) tools: Vec<ToolEntry>,
    pub(crate) recent: Vec<String>,
    pub(crate) tasks: Vec<TaskEntry>,
    pub(crate) alerts: Vec<AlertEntry>,
    pub(crate) activity: Vec<ActivityEntry>,
    pub(crate) connected: Option<bool>,
    pub(crate) unread: u64,
    pub(crate) core_mib: Option<f64>,
    pub(crate) service_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolStatusInfo {
    pub(crate) label: String,
    pub(crate) tone: Tone,
    pub(crate) is_ready: bool,
    pub(crate) needs_attention: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskStatusInfo {
    pub(crate) label: String,
    pub(crate) tone: Tone,
    pub(crate) cancellable: bool,
    pub(crate) is_active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AlertLevelInfo {
    pub(crate) label: &'static str,
    pub(crate) tone: Tone,
    pub(crate) icon: IconName,
}

impl SnapshotView {
    pub(crate) fn parse(value: &Value) -> Self {
        let Some(obj) = value.as_object() else {
            return Self::default();
        };

        let mut seen_tool_ids = HashSet::new();
        let tools = obj
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let m = item.as_object()?;
                        let id = read_str(m.get("id")).trim().to_string();
                        if id.is_empty() || !seen_tool_ids.insert(id.to_ascii_lowercase()) {
                            return None;
                        }
                        let raw_title = read_str(m.get("title")).trim();
                        let title = if raw_title.is_empty() {
                            id.clone()
                        } else {
                            raw_title.to_string()
                        };
                        let icon_raw = read_str(m.get("icon")).trim();
                        let icon = (!icon_raw.is_empty()).then(|| icon_raw.to_string());
                        let raw_state = read_str(m.get("state")).trim();
                        let enabled = m.get("enabled").and_then(Value::as_bool);
                        let read_state = m
                            .get("readState")
                            .and_then(Value::as_str)
                            .and_then(parse_read_state_token);
                        let read_hint = read_str(m.get("readHint"));
                        let allow_read_state = match enabled {
                            Some(true) => true,
                            Some(false) => false,
                            None => !is_disabled_state(raw_state),
                        };
                        let state = if let Some(rs) = read_state
                            && allow_read_state
                        {
                            encode_read_state(rs, read_hint)
                        } else if raw_state.starts_with(READ_STATE_PREFIX) {
                            String::new()
                        } else {
                            raw_state.to_string()
                        };
                        Some(ToolEntry {
                            id,
                            title,
                            description: read_str(m.get("description")).trim().to_string(),
                            category: read_str(m.get("category")).trim().to_string(),
                            state,
                            favorite: m.get("favorite").and_then(Value::as_bool).unwrap_or(false),
                            enabled,
                            icon,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let recent = obj
            .get("recent")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let tasks = obj
            .get("tasks")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let m = item.as_object()?;
                        let id = read_str(m.get("id")).trim().to_string();
                        if id.is_empty() {
                            return None;
                        }
                        let raw_title = read_str(m.get("title")).trim();
                        let title = if raw_title.is_empty() {
                            id.clone()
                        } else {
                            raw_title.to_string()
                        };
                        let progress = m
                            .get("progress")
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite())
                            .map(|v| v.clamp(0.0, 1.0))
                            .unwrap_or(0.0);
                        Some(TaskEntry {
                            id,
                            title,
                            progress,
                            state: read_str(m.get("state")).trim().to_string(),
                            cancellable: m.get("cancellable").and_then(Value::as_bool),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let alerts = obj
            .get("alerts")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let m = item.as_object()?;
                        let title = read_str(m.get("title")).trim().to_string();
                        let body = read_str(m.get("body")).trim().to_string();
                        let tool = read_str(m.get("tool")).trim().to_string();
                        let level = read_str(m.get("level")).trim().to_string();
                        if title.is_empty() && body.is_empty() {
                            return None;
                        }
                        Some(AlertEntry {
                            title,
                            body,
                            tool,
                            level,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let activity = obj
            .get("activity")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let m = item.as_object()?;
                        let title = read_str(m.get("title")).trim().to_string();
                        if title.is_empty() {
                            return None;
                        }
                        Some(ActivityEntry {
                            title,
                            time: read_str(m.get("time")).trim().to_string(),
                            tool: read_str(m.get("tool")).trim().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let connected = obj.get("connected").and_then(Value::as_bool);
        let unread = obj
            .get("unread")
            .and_then(Value::as_u64)
            .or_else(|| {
                obj.get("unread")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| v.floor() as u64)
            })
            .unwrap_or(0);
        // Hide core memory when absent, zero, negative, or non-finite.
        let core_mib = obj
            .get("coreMiB")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0);
        let error_raw = read_str(obj.get("_error")).trim();
        let service_error = (!error_raw.is_empty()).then(|| error_raw.to_string());

        Self {
            tools,
            recent,
            tasks,
            alerts,
            activity,
            connected,
            unread,
            core_mib,
            service_error,
        }
    }

    pub(crate) fn find_tool(&self, id: &str) -> Option<&ToolEntry> {
        self.tools
            .iter()
            .find(|tool| tool.id.eq_ignore_ascii_case(id))
    }

    pub(crate) fn favorite_tools(&self) -> Vec<&ToolEntry> {
        self.tools.iter().filter(|tool| tool.favorite).collect()
    }

    /// Recent tools for the sidebar, excluding favorites so the same tool never appears twice.
    pub(crate) fn sidebar_recent_tools(&self, limit: usize) -> Vec<&ToolEntry> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for id in &self.recent {
            let Some(tool) = self.find_tool(id) else {
                continue;
            };
            if tool.favorite || !seen.insert(tool.id.to_ascii_lowercase()) {
                continue;
            }
            out.push(tool);
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Prioritized quick-launch tools for Home: explicitly pinned tools first (in pin order,
    /// skipping missing ids), then enabled favorites, recent, ready, and remaining enabled tools.
    pub(crate) fn quick_tools(&self, pinned: &[String], limit: usize) -> Vec<&ToolEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for id in pinned {
            if let Some(tool) = self.find_tool(id)
                && seen.insert(tool.id.to_ascii_lowercase())
            {
                out.push(tool);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        for tool in self.tools.iter().filter(|t| t.favorite && t.is_enabled()) {
            if seen.insert(tool.id.to_ascii_lowercase()) {
                out.push(tool);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        for id in &self.recent {
            if let Some(tool) = self.find_tool(id)
                && tool.is_enabled()
                && seen.insert(tool.id.to_ascii_lowercase())
            {
                out.push(tool);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        for tool in &self.tools {
            if tool.is_enabled()
                && tool_status_for(tool).is_ready
                && seen.insert(tool.id.to_ascii_lowercase())
            {
                out.push(tool);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        for tool in &self.tools {
            if tool.is_enabled() && seen.insert(tool.id.to_ascii_lowercase()) {
                out.push(tool);
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    pub(crate) fn categories(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for tool in &self.tools {
            if tool.category.is_empty() {
                continue;
            }
            let key = tool.category.to_lowercase();
            if seen.insert(key) {
                out.push(tool.category.clone());
            }
        }
        out
    }

    pub(crate) fn has_tool_read_states(&self) -> bool {
        self.tools.iter().any(|t| tool_read_state(t).is_some())
    }

    pub(crate) fn read_state_count(&self, state: ToolReadState) -> usize {
        self.tools
            .iter()
            .filter(|t| tool_read_state(t).is_some_and(|(actual, _)| actual == state))
            .count()
    }

    pub(crate) fn enabled_tool_count(&self) -> usize {
        self.tools
            .iter()
            .filter(|t| tool_is_enabled_effective(t))
            .count()
    }

    pub(crate) fn ready_tool_count(&self) -> usize {
        self.tools
            .iter()
            .filter(|t| tool_status_for(t).is_ready)
            .count()
    }

    pub(crate) fn attention_tool_count(&self) -> usize {
        self.tools
            .iter()
            .filter(|t| tool_status_for(t).needs_attention)
            .count()
    }

    pub(crate) fn favorite_tool_count(&self) -> usize {
        self.tools.iter().filter(|t| t.favorite).count()
    }

    pub(crate) fn active_task_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| task_status(&t.state).is_active)
            .count()
    }

    pub(crate) fn highest_alert_tone(&self) -> Tone {
        let mut tone = Tone::Neutral;
        for alert in &self.alerts {
            let candidate = alert_level(&alert.level).tone;
            let rank = tone_severity(candidate);
            if rank > tone_severity(tone) {
                tone = candidate;
            }
        }
        tone
    }
}

fn tone_severity(tone: Tone) -> u8 {
    match tone {
        Tone::Danger => 4,
        Tone::Warning => 3,
        Tone::Accent => 2,
        Tone::Success => 1,
        Tone::Neutral => 0,
    }
}

fn read_str(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn parse_read_state_token(raw: &str) -> Option<ToolReadState> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "unchecked" => Some(ToolReadState::Unchecked),
        "loading" => Some(ToolReadState::Loading),
        "ready" => Some(ToolReadState::Ready),
        "action" => Some(ToolReadState::Action),
        "retry" => Some(ToolReadState::Retry),
        _ => None,
    }
}

fn read_state_token(state: ToolReadState) -> &'static str {
    match state {
        ToolReadState::Unchecked => "unchecked",
        ToolReadState::Loading => "loading",
        ToolReadState::Ready => "ready",
        ToolReadState::Action => "action",
        ToolReadState::Retry => "retry",
    }
}

fn is_disabled_state(raw: &str) -> bool {
    matches!(raw.trim().to_ascii_lowercase().as_str(), "disabled" | "已禁用")
}

pub(crate) fn tool_is_enabled_effective(tool: &ToolEntry) -> bool {
    match tool.enabled {
        Some(flag) => flag,
        None => !is_disabled_state(&tool.state),
    }
}

fn encode_read_state(read_state: ToolReadState, read_hint: &str) -> String {
    let hint = read_hint.trim().replace('\u{1f}', " ");
    let token = read_state_token(read_state);
    if hint.is_empty() {
        format!("{READ_STATE_PREFIX}{token}")
    } else {
        format!("{READ_STATE_PREFIX}{token}\u{1f}{hint}")
    }
}

fn parse_encoded_read_state(raw: &str) -> Option<(ToolReadState, Option<&str>)> {
    let rest = raw.strip_prefix(READ_STATE_PREFIX)?;
    let (token, hint) = match rest.split_once('\u{1f}') {
        Some((token, hint)) => {
            let trimmed = hint.trim();
            (token, (!trimmed.is_empty()).then_some(trimmed))
        }
        None => (rest, None),
    };
    Some((parse_read_state_token(token)?, hint))
}

pub(crate) fn tool_read_state(tool: &ToolEntry) -> Option<(ToolReadState, Option<&str>)> {
    if !tool_is_enabled_effective(tool) {
        return None;
    }
    parse_encoded_read_state(&tool.state)
}

pub(crate) fn tool_read_hint(tool: &ToolEntry) -> Option<String> {
    let (read_state, hint) = tool_read_state(tool)?;
    if let Some(text) = hint {
        return Some(text.to_string());
    }
    Some(
        match read_state {
            ToolReadState::Unchecked => "已启用，打开后读取实时状态",
            ToolReadState::Loading => "正在读取实时状态",
            ToolReadState::Ready => "上次读取已成功",
            ToolReadState::Action => "需要完成下一步操作",
            ToolReadState::Retry => "上次读取失败，打开后重试",
        }
        .to_string(),
    )
}

pub(crate) fn push_tool_read_state_counts(snapshot: &SnapshotView, parts: &mut Vec<String>) {
    if snapshot.has_tool_read_states() {
        let ready = snapshot.ready_tool_count();
        let loading = snapshot.read_state_count(ToolReadState::Loading);
        let unchecked = snapshot.read_state_count(ToolReadState::Unchecked);
        if ready > 0 {
            parts.push(format!("{ready} 个就绪"));
        }
        if loading > 0 {
            parts.push(format!("{loading} 个读取中"));
        }
        if unchecked > 0 {
            parts.push(format!("{unchecked} 个可打开"));
        }
        if ready == 0 && loading == 0 && unchecked == 0 {
            parts.push(format!("{} 个已启用", snapshot.enabled_tool_count()));
        }
    } else {
        parts.push(format!("{} 个就绪", snapshot.ready_tool_count()));
    }
}

fn read_state_status(read_state: ToolReadState) -> ToolStatusInfo {
    match read_state {
        ToolReadState::Unchecked => ToolStatusInfo {
            label: "可打开".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        ToolReadState::Loading => ToolStatusInfo {
            label: "读取中".to_string(),
            tone: Tone::Accent,
            is_ready: false,
            needs_attention: false,
        },
        ToolReadState::Ready => ToolStatusInfo {
            label: "就绪".to_string(),
            tone: Tone::Success,
            is_ready: true,
            needs_attention: false,
        },
        ToolReadState::Action => ToolStatusInfo {
            label: "待操作".to_string(),
            tone: Tone::Warning,
            is_ready: false,
            needs_attention: true,
        },
        ToolReadState::Retry => ToolStatusInfo {
            label: "需重试".to_string(),
            tone: Tone::Danger,
            is_ready: false,
            needs_attention: true,
        },
    }
}

pub(crate) fn tool_status_for(tool: &ToolEntry) -> ToolStatusInfo {
    if !tool_is_enabled_effective(tool) {
        return ToolStatusInfo {
            label: "已禁用".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        };
    }
    if let Some((read_state, _)) = parse_encoded_read_state(&tool.state) {
        return read_state_status(read_state);
    }
    tool_status(&tool.state)
}

pub(crate) fn tool_status(raw: &str) -> ToolStatusInfo {
    if let Some((read_state, _)) = parse_encoded_read_state(raw) {
        return read_state_status(read_state);
    }
    let trimmed = raw.trim();
    let key = trimmed.to_ascii_lowercase();
    match key.as_str() {
        "ready" | "ok" | "available" | "idle" | "就绪" | "可用" => ToolStatusInfo {
            label: "就绪".to_string(),
            tone: Tone::Success,
            is_ready: true,
            needs_attention: false,
        },
        "running" | "active" | "运行中" => ToolStatusInfo {
            label: "运行中".to_string(),
            tone: Tone::Success,
            is_ready: true,
            needs_attention: false,
        },
        "connected" | "已连接" => ToolStatusInfo {
            label: "已连接".to_string(),
            tone: Tone::Success,
            is_ready: true,
            needs_attention: false,
        },
        "starting" | "loading" | "syncing" | "busy" | "pending" | "启动中" | "加载中"
        | "同步中" => ToolStatusInfo {
            label: match key.as_str() {
                "loading" | "加载中" => "加载中",
                "syncing" | "同步中" => "同步中",
                "busy" => "处理中",
                "pending" => "等待中",
                _ => "启动中",
            }
            .to_string(),
            tone: Tone::Accent,
            is_ready: true,
            needs_attention: false,
        },
        "degraded" | "warning" | "attention" | "needs_attention" | "needs-attention" | "降级"
        | "警告" | "待处理" | "需要关注" => ToolStatusInfo {
            label: match key.as_str() {
                "warning" | "警告" => "警告",
                "attention" | "needs_attention" | "needs-attention" | "待处理" | "需要关注" => {
                    "需关注"
                }
                _ => "部分异常",
            }
            .to_string(),
            tone: Tone::Warning,
            is_ready: false,
            needs_attention: true,
        },
        "error" | "failed" | "unavailable" | "offline" | "broken" | "错误" | "异常" | "失败"
        | "不可用" | "离线" => ToolStatusInfo {
            label: match key.as_str() {
                "unavailable" | "不可用" => "不可用",
                "offline" | "离线" => "离线",
                "failed" | "失败" => "失败",
                _ => "异常",
            }
            .to_string(),
            tone: Tone::Danger,
            is_ready: false,
            needs_attention: true,
        },
        "paused" | "已暂停" => ToolStatusInfo {
            label: "已暂停".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        "stopped" | "已停止" => ToolStatusInfo {
            label: "已停止".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        "disabled" | "已禁用" => ToolStatusInfo {
            label: "已禁用".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        "not_configured" | "not-configured" | "unconfigured" | "未配置" => ToolStatusInfo {
            label: "未配置".to_string(),
            tone: Tone::Warning,
            is_ready: false,
            needs_attention: true,
        },
        "in_development" | "in-development" | "beta" | "开发中" => ToolStatusInfo {
            label: "开发中".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        "" => ToolStatusInfo {
            label: "未知".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
        _ => ToolStatusInfo {
            label: trimmed.to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        },
    }
}

pub(crate) fn task_status(raw: &str) -> TaskStatusInfo {
    let trimmed = raw.trim();
    let key = trimmed.to_ascii_lowercase();
    match key.as_str() {
        "running" | "active" | "in_progress" | "in-progress" | "运行中" | "进行中" => {
            TaskStatusInfo {
                label: "运行中".to_string(),
                tone: Tone::Accent,
                cancellable: true,
                is_active: true,
            }
        }
        "queued" | "pending" | "waiting" | "等待中" | "排队中" => TaskStatusInfo {
            label: "等待中".to_string(),
            tone: Tone::Neutral,
            cancellable: true,
            is_active: true,
        },
        "paused" | "已暂停" => TaskStatusInfo {
            label: "已暂停".to_string(),
            tone: Tone::Warning,
            cancellable: true,
            is_active: true,
        },
        "cancelling" | "canceling" | "取消中" => TaskStatusInfo {
            label: "取消中".to_string(),
            tone: Tone::Warning,
            cancellable: false,
            is_active: true,
        },
        "completed" | "done" | "succeeded" | "success" | "已完成" => TaskStatusInfo {
            label: "已完成".to_string(),
            tone: Tone::Success,
            cancellable: false,
            is_active: false,
        },
        "failed" | "error" | "失败" | "异常" => TaskStatusInfo {
            label: "失败".to_string(),
            tone: Tone::Danger,
            cancellable: false,
            is_active: false,
        },
        "cancelled" | "canceled" | "已取消" => TaskStatusInfo {
            label: "已取消".to_string(),
            tone: Tone::Neutral,
            cancellable: false,
            is_active: false,
        },
        "" => TaskStatusInfo {
            label: "运行中".to_string(),
            tone: Tone::Accent,
            cancellable: true,
            is_active: true,
        },
        _ => TaskStatusInfo {
            label: trimmed.to_string(),
            tone: Tone::Neutral,
            cancellable: true,
            is_active: true,
        },
    }
}

/// Maps optional `alerts[].level` to semantic tone, icon, and optional concise Chinese badge.
pub(crate) fn alert_level(raw: &str) -> AlertLevelInfo {
    let key = raw.trim().to_ascii_lowercase();
    match key.as_str() {
        "error" | "critical" | "danger" | "fatal" | "错误" | "严重" | "异常" | "失败" => {
            AlertLevelInfo {
                label: "严重",
                tone: Tone::Danger,
                icon: IconName::Error,
            }
        }
        "warning" | "warn" | "degraded" | "attention" | "警告" | "注意" | "降级" => {
            AlertLevelInfo {
                label: "警告",
                tone: Tone::Warning,
                icon: IconName::Warning,
            }
        }
        "info" | "notice" | "hint" | "信息" | "提示" => AlertLevelInfo {
            label: "信息",
            tone: Tone::Accent,
            icon: IconName::Info,
        },
        "success" | "ok" | "resolved" | "正常" | "成功" | "已恢复" => AlertLevelInfo {
            label: "正常",
            tone: Tone::Success,
            icon: IconName::Success,
        },
        _ => AlertLevelInfo {
            label: "",
            tone: Tone::Warning,
            icon: IconName::Warning,
        },
    }
}

/// Normalizes text matching legacy `ToolSearchMatcher`: separator folding and lowercasing.
fn normalize_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_whitespace() || matches!(ch, '-' | '_' | '/' | '.') {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out.trim().to_string()
}

/// Returns a relevance score (higher is better), or `None` if any query term is missing.
pub(crate) fn search_score(query: &str, tool: &ToolEntry) -> Option<i32> {
    let phrase = normalize_search(query);
    if phrase.is_empty() {
        return Some(0);
    }
    let title = normalize_search(&tool.title);
    let id = normalize_search(&tool.id);
    let description = normalize_search(&tool.description);
    let category = normalize_search(&tool.category);
    let status = normalize_search(&tool_status_for(tool).label);
    let (raw_state, read_hint) = match parse_encoded_read_state(&tool.state) {
        Some((read_state, _)) if tool_is_enabled_effective(tool) => (
            normalize_search(read_state_token(read_state)),
            normalize_search(tool_read_hint(tool).as_deref().unwrap_or("")),
        ),
        Some(_) => (String::new(), String::new()),
        None => (normalize_search(&tool.state), String::new()),
    };

    let words: Vec<&str> = phrase.split(' ').filter(|w| !w.is_empty()).collect();
    let haystack = [
        title.as_str(),
        id.as_str(),
        description.as_str(),
        category.as_str(),
        status.as_str(),
        raw_state.as_str(),
        read_hint.as_str(),
    ]
    .join(" ");

    if !words.iter().all(|word| haystack.contains(word)) {
        return None;
    }
    if title == phrase || id == phrase {
        return Some(100);
    }
    if title.starts_with(&phrase) || id.starts_with(&phrase) {
        return Some(80);
    }
    if words
        .iter()
        .all(|word| title.contains(word) || id.contains(word))
    {
        return Some(60);
    }
    Some(20)
}

/// Resolves a tool's icon from optional `tools[].icon` first, falling back to heuristics.
pub(crate) fn resolve_tool_icon(tool: &ToolEntry) -> IconName {
    tool.icon
        .as_deref()
        .and_then(icon_from_name)
        .unwrap_or_else(|| tool_icon(&tool.id, &tool.title, &tool.category))
}

/// Maps an explicit icon hint string (case/separator insensitive) to a built-in CPUI icon.
pub(crate) fn icon_from_name(raw: &str) -> Option<IconName> {
    let key = normalize_search(raw);
    if key.is_empty() {
        return None;
    }
    let icon = match key.as_str() {
        "alarm" | "alarm clock" => IconName::AlarmClock,
        "archive" => IconName::Archive,
        "bell" | "notify" | "notification" | "toast" => IconName::Bell,
        "bell off" | "mute" => IconName::BellOff,
        "bluetooth" => IconName::Bluetooth,
        "bookmark" => IconName::Bookmark,
        "bug" | "debug" => IconName::Bug,
        "calendar" => IconName::Calendar,
        "camera" => IconName::Camera,
        "check" => IconName::Check,
        "clipboard" | "paste" => IconName::Clipboard,
        "clipboard check" => IconName::ClipboardCheck,
        "clock" => IconName::Clock,
        "cloud" | "backup" => IconName::Cloud,
        "code" | "dev" => IconName::Code,
        "compass" => IconName::Compass,
        "copy" => IconName::Copy,
        "cpu" | "perf" | "performance" => IconName::Cpu,
        "database" | "db" | "sql" => IconName::Database,
        "download" => IconName::Download,
        "edit" => IconName::Edit,
        "error" => IconName::Error,
        "file" => IconName::File,
        "file code" => IconName::FileCode,
        "file text" | "doc" | "document" | "note" => IconName::FileText,
        "filter" => IconName::Filter,
        "folder" | "directory" => IconName::Folder,
        "gear" | "settings" => IconName::Settings,
        "git" | "git branch" => IconName::GitBranch,
        "globe" | "web" | "browser" | "network" => IconName::Globe,
        "hard drive" | "disk" | "storage" => IconName::HardDrive,
        "headphones" => IconName::Headphones,
        "history" => IconName::History,
        "home" => IconName::Home,
        "image" | "photo" | "screenshot" | "ocr" => IconName::Image,
        "inbox" => IconName::Inbox,
        "info" => IconName::Info,
        "key" | "secret" | "password" => IconName::Key,
        "keyboard" | "ime" | "shortcut" | "hotkey" => IconName::Keyboard,
        "layers" => IconName::Layers,
        "link" | "url" => IconName::Link,
        "list" => IconName::List,
        "lock" => IconName::Lock,
        "mail" | "email" => IconName::Mail,
        "map" => IconName::Map,
        "message" | "message square" | "chat" => IconName::MessageSquare,
        "mic" | "microphone" | "voice" => IconName::Mic,
        "modules" | "grid" | "apps" => IconName::Modules,
        "monitor" | "screen" | "display" | "window" => IconName::Monitor,
        "music" => IconName::Music,
        "package" | "plugin" | "module" => IconName::Package,
        "palette" | "color" | "theme" => IconName::Palette,
        "pin" => IconName::Pin,
        "play" => IconName::Play,
        "power" => IconName::Power,
        "printer" | "print" => IconName::Printer,
        "refresh" | "reload" => IconName::Refresh,
        "rocket" | "launch" => IconName::Rocket,
        "save" => IconName::Save,
        "scissors" | "cut" => IconName::Scissors,
        "search" => IconName::Search,
        "send" | "transfer" | "drop" => IconName::Send,
        "server" | "service" => IconName::Server,
        "share" => IconName::Share,
        "shield" | "security" => IconName::Shield,
        "shield check" => IconName::ShieldCheck,
        "smartphone" | "phone" | "mobile" | "android" | "ios" => IconName::Smartphone,
        "sparkle" | "sparkles" | "ai" => IconName::Sparkle,
        "star" | "favorite" => IconName::Star,
        "success" => IconName::Success,
        "sync" => IconName::Sync,
        "tag" => IconName::Tag,
        "terminal" | "shell" | "cli" | "cmd" => IconName::Terminal,
        "timer" | "schedule" => IconName::Timer,
        "trash" | "clean" | "cleaner" => IconName::Trash,
        "unlock" => IconName::Unlock,
        "upload" => IconName::Upload,
        "usb" => IconName::Usb,
        "video" => IconName::Video,
        "volume" | "audio" | "sound" | "speaker" => IconName::Volume,
        "warning" | "warn" => IconName::Warning,
        "wifi" | "lan" => IconName::Wifi,
        "wifi off" | "offline" => IconName::WifiOff,
        "wrench" | "tool" | "tools" => IconName::Wrench,
        "zap" | "quick" | "action" => IconName::Zap,
        "zoom in" => IconName::ZoomIn,
        "zoom out" => IconName::ZoomOut,
        _ => return None,
    };
    Some(icon)
}

/// Chooses a crisp built-in icon deterministically from a tool's id, title, and category.
pub(crate) fn tool_icon(id: &str, title: &str, category: &str) -> IconName {
    let key = format!("{} {} {}", id, title, category).to_lowercase();
    let has = |terms: &[&str]| terms.iter().any(|t| key.contains(t));

    if has(&["notify", "notification", "toast", "通知", "提醒"]) {
        IconName::Bell
    } else if has(&["paste", "clipboard", "剪贴板", "粘贴"]) {
        IconName::Clipboard
    } else if has(&[
        "image",
        "screenshot",
        "photo",
        "ocr",
        "图片",
        "截图",
        "图像",
    ]) {
        IconName::Image
    } else if has(&[
        "ime",
        "input",
        "keyboard",
        "shortcut",
        "hotkey",
        "输入法",
        "快捷键",
        "键盘",
    ]) {
        IconName::Keyboard
    } else if has(&["transfer", "send", "share", "drop", "传输", "互传", "分享"]) {
        IconName::Send
    } else if has(&["sync", "backup", "cloud", "同步", "备份", "云"]) {
        IconName::Cloud
    } else if has(&["terminal", "shell", "cli", "cmd", "终端", "命令行"]) {
        IconName::Terminal
    } else if has(&["file", "folder", "explorer", "disk", "文件", "目录", "磁盘"]) {
        IconName::Folder
    } else if has(&[
        "web", "browser", "http", "proxy", "network", "网页", "网络", "代理",
    ]) {
        IconName::Globe
    } else if has(&[
        "screen", "display", "monitor", "window", "屏幕", "显示", "窗口",
    ]) {
        IconName::Monitor
    } else if has(&["phone", "mobile", "android", "ios", "手机", "移动"]) {
        IconName::Smartphone
    } else if has(&[
        "audio", "sound", "volume", "speaker", "音量", "音频", "声音",
    ]) {
        IconName::Volume
    } else if has(&["mic", "voice", "speech", "语音", "麦克风"]) {
        IconName::Mic
    } else if has(&["security", "shield", "auth", "permission", "安全", "权限"]) {
        IconName::Shield
    } else if has(&["key", "secret", "password", "token", "密钥", "密码"]) {
        IconName::Key
    } else if has(&["code", "dev", "git", "json", "开发", "代码"]) {
        IconName::Code
    } else if has(&["color", "theme", "palette", "颜色", "主题", "配色"]) {
        IconName::Palette
    } else if has(&[
        "timer", "clock", "schedule", "reminder", "计时", "定时", "日程",
    ]) {
        IconName::Timer
    } else if has(&["database", "sql", "storage", "数据库", "存储"]) {
        IconName::Database
    } else if has(&["cpu", "perf", "monitor", "system", "性能", "系统", "诊断"]) {
        IconName::Cpu
    } else if has(&["link", "url", "bookmark", "链接", "书签"]) {
        IconName::Link
    } else if has(&["text", "note", "markdown", "doc", "文本", "笔记", "文档"]) {
        IconName::FileText
    } else if has(&["wifi", "lan", "局域网", "无线"]) {
        IconName::Wifi
    } else if has(&["package", "plugin", "module", "插件", "扩展", "模块"]) {
        IconName::Package
    } else {
        IconName::Wrench
    }
}

pub(crate) fn format_core_memory(core_mib: f64) -> String {
    if core_mib >= 100.0 {
        format!("{core_mib:.0} MiB")
    } else {
        format!("{core_mib:.1} MiB")
    }
}

pub(crate) fn connection_state(
    connected: Option<bool>,
    service_error: Option<&str>,
) -> (&'static str, Tone) {
    match (connected, service_error.is_some()) {
        (Some(true), false) => ("服务已连接", Tone::Success),
        (Some(true), true) => ("连接异常", Tone::Warning),
        (Some(false), _) => ("服务未连接", Tone::Danger),
        (None, true) => ("连接异常", Tone::Danger),
        (None, false) => ("状态未知", Tone::Neutral),
    }
}

fn system_title(route: &str) -> Option<&'static str> {
    Some(match route {
        "home" | "" => "工作台",
        "tools" => "全部工具",
        "notifications" => "通知中心",
        "system" => "系统状态",
        "settings" => "设置",
        "activity" => "活动记录",
        "diagnostics" => "系统检测",
        "logs" => "运行日志",
        "palette" => "快捷搜索",
        "shortcuts" => "快捷键",
        "modules" => "功能组件",
        "services" => "后台服务",
        "packages" => "更新与安装包",
        "permissions" => "权限记录",
        "ddns" => "动态域名解析",
        _ => return None,
    })
}

pub(crate) fn route_display_title<'a>(route: &str, snapshot: &'a SnapshotView) -> &'a str {
    if let Some(title) = system_title(route) { return title; }
    snapshot.find_tool(route).map(|tool| tool.title.as_str()).unwrap_or("工具")
}

pub(crate) fn is_tool_route(route: &str) -> bool {
    system_title(route).is_none()
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeId};
    use cpui::{App, Context, Offscreen, Tone, Ui};
    use serde_json::{Value, json};

    use super::{
        SnapshotView, ToolReadState, search_score, tool_is_enabled_effective, tool_read_hint,
        tool_read_state, tool_status_for,
    };
    use crate::{Workspace, light_theme};

    struct TestApp {
        workspace: Workspace,
        route: String,
        snapshot: Value,
        events: Vec<(String, Value)>,
    }

    impl App for TestApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let event = self.workspace.show(ui, &self.route, &self.snapshot, |_| {});
            if let Some(ev) = event {
                self.events.push(ev);
            }
        }
    }

    fn node_of(ctx: &Context, id: NodeId) -> Option<Node> {
        ctx.accessibility()
            .nodes
            .into_iter()
            .find(|(nid, _)| *nid == id)
            .map(|(_, node)| node)
    }

    fn find_node(ctx: &Context, role: Role, label_contains: &str) -> NodeId {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find_map(|(id, node)| {
                let matches = node.label().is_some_and(|s| s.contains(label_contains))
                    || node.value().is_some_and(|s| s.contains(label_contains));
                (node.role() == role && matches).then_some(*id)
            })
            .unwrap_or_else(|| {
                panic!("missing node role={role:?} matching {label_contains:?}");
            })
    }

    fn has_text(ctx: &Context, needle: &str) -> bool {
        ctx.accessibility().nodes.iter().any(|(_, node)| {
            node.label().is_some_and(|s| s.contains(needle))
                || node.value().is_some_and(|s| s.contains(needle))
        })
    }

    fn has_role_label(ctx: &Context, role: Role, needle: &str) -> bool {
        ctx.accessibility().nodes.iter().any(|(_, node)| {
            node.role() == role
                && (node.label().is_some_and(|s| s.contains(needle))
                    || node.value().is_some_and(|s| s.contains(needle)))
        })
    }

    fn click_node(ctx: &mut Context, target: &mut Offscreen, app: &mut TestApp, node: NodeId) {
        let req = ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: node,
            data: None,
        };
        assert!(ctx.accessibility_action(req));
        ctx.frame(target, app);
    }

    fn settled_ctx() -> Context {
        let mut theme = light_theme();
        theme.motion = 0.0;
        Context::new(theme)
    }

    #[test]
    fn tool_read_state_separates_enabled_from_verified() {
        let unchecked_tools: Vec<Value> = (1..=19)
            .map(|idx| {
                json!({
                    "id": format!("tool-{idx}"),
                    "title": format!("工具 {idx}"),
                    "description": "启用但尚未读取实时状态",
                    "category": "效率",
                    "state": "ready",
                    "enabled": true,
                    "readState": "unchecked",
                    "readHint": "打开后检查实时状态"
                })
            })
            .collect();
        let unchecked_snapshot = json!({ "tools": unchecked_tools });
        let view = SnapshotView::parse(&unchecked_snapshot);
        assert_eq!(view.tools.len(), 19);
        assert_eq!(view.enabled_tool_count(), 19);
        assert!(view.has_tool_read_states());
        assert_eq!(view.ready_tool_count(), 0);
        assert_eq!(view.attention_tool_count(), 0);
        assert_eq!(view.read_state_count(ToolReadState::Unchecked), 19);
        let first_status = tool_status_for(&view.tools[0]);
        assert_eq!(first_status.label, "可打开");
        assert_eq!(first_status.tone, Tone::Neutral);
        assert!(!first_status.is_ready);
        assert!(!first_status.needs_attention);
        assert_eq!(
            tool_read_hint(&view.tools[0]).as_deref(),
            Some("打开后检查实时状态")
        );
        assert_eq!(search_score("mpt", &view.tools[0]), None);
        assert!(search_score("可打开", &view.tools[0]).is_some());
        assert!(search_score("实时状态", &view.tools[0]).is_some());

        let mut ctx = settled_ctx();
        let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        let mut app = TestApp {
            workspace: Workspace::default(),
            route: "home".to_string(),
            snapshot: unchecked_snapshot,
            events: Vec::new(),
        };
        ctx.frame(&mut target, &mut app);
        assert!(!has_text(&ctx, "19 个就绪"));
        assert!(has_text(&ctx, "19 个工具"));
        assert!(has_text(&ctx, "19 个可打开"));
        assert!(has_text(&ctx, "打开后检查实时状态"));
        let home_tile = find_node(&ctx, Role::Button, "打开 工具 1");
        assert!(!node_of(&ctx, home_tile).unwrap().is_disabled());
        click_node(&mut ctx, &mut target, &mut app, home_tile);
        assert_eq!(
            app.events.pop(),
            Some(("navigate".to_string(), json!({ "id": "tool-1" })))
        );

        app.route = "tools".to_string();
        ctx.frame(&mut target, &mut app);
        assert!(!has_text(&ctx, "19 个就绪"));
        assert!(has_text(&ctx, "19 个可打开"));
        let open_first = find_node(&ctx, Role::Button, "打开 工具 1");
        assert!(!node_of(&ctx, open_first).unwrap().is_disabled());
        click_node(&mut ctx, &mut target, &mut app, open_first);
        assert_eq!(
            app.events.pop(),
            Some(("navigate".to_string(), json!({ "id": "tool-1" })))
        );
        let ready_filter = find_node(&ctx, Role::RadioButton, "就绪");
        click_node(&mut ctx, &mut target, &mut app, ready_filter);
        assert!(has_text(&ctx, "未找到匹配的工具"));

        let mixed_snapshot = json!({
            "tools": [
                {
                    "id": "unchecked",
                    "title": "待检工具",
                    "description": "尚未读取",
                    "category": "效率",
                    "state": "ready",
                    "enabled": true,
                    "readState": "unchecked",
                    "readHint": "可打开检查"
                },
                {
                    "id": "loading",
                    "title": "读取工具",
                    "description": "正在检查",
                    "category": "效率",
                    "state": "ready",
                    "enabled": true,
                    "readState": "loading"
                },
                {
                    "id": "ready",
                    "title": "就绪工具",
                    "description": "上次成功",
                    "category": "效率",
                    "state": "ready",
                    "enabled": true,
                    "readState": "ready",
                    "readHint": "上次读取成功"
                },
                {
                    "id": "action",
                    "title": "操作工具",
                    "description": "需要授权",
                    "category": "系统",
                    "state": "ready",
                    "enabled": true,
                    "readState": "action",
                    "readHint": "请先完成授权步骤"
                },
                {
                    "id": "retry",
                    "title": "重试工具",
                    "description": "上次超时",
                    "category": "系统",
                    "state": "ready",
                    "enabled": true,
                    "readState": "retry",
                    "readHint": "上次打开失败，点击重试"
                },
                {
                    "id": "disabled-explicit",
                    "title": "禁用覆盖工具",
                    "description": "已停用",
                    "category": "系统",
                    "state": "ready",
                    "enabled": false,
                    "readState": "ready",
                    "readHint": "不应显示"
                },
                {
                    "id": "disabled-state",
                    "title": "状态禁用工具",
                    "description": "状态为禁用",
                    "category": "系统",
                    "state": "disabled",
                    "readState": "ready",
                    "readHint": "不应显示"
                },
                {
                    "id": "spoofed",
                    "title": "伪造前缀工具",
                    "state": "\u{1f}mpt-read:ready"
                }
            ]
        });
        let mixed = SnapshotView::parse(&mixed_snapshot);
        assert_eq!(mixed.tools.len(), 8);
        assert_eq!(mixed.enabled_tool_count(), 6);
        assert_eq!(mixed.ready_tool_count(), 1);
        assert_eq!(mixed.attention_tool_count(), 2);
        assert_eq!(mixed.read_state_count(ToolReadState::Unchecked), 1);
        assert_eq!(mixed.read_state_count(ToolReadState::Loading), 1);
        assert_eq!(mixed.read_state_count(ToolReadState::Ready), 1);
        assert_eq!(mixed.read_state_count(ToolReadState::Action), 1);
        assert_eq!(mixed.read_state_count(ToolReadState::Retry), 1);
        assert_eq!(
            tool_status_for(mixed.find_tool("loading").unwrap()).label,
            "读取中"
        );
        assert!(!tool_status_for(mixed.find_tool("loading").unwrap()).is_ready);
        assert_eq!(
            tool_read_hint(mixed.find_tool("loading").unwrap()).as_deref(),
            Some("正在读取实时状态")
        );
        assert!(tool_status_for(mixed.find_tool("ready").unwrap()).is_ready);
        assert_eq!(
            tool_status_for(mixed.find_tool("action").unwrap()).label,
            "待操作"
        );
        assert!(tool_status_for(mixed.find_tool("action").unwrap()).needs_attention);
        assert_eq!(
            tool_status_for(mixed.find_tool("retry").unwrap()).label,
            "需重试"
        );
        assert!(tool_status_for(mixed.find_tool("retry").unwrap()).needs_attention);
        for disabled_id in ["disabled-explicit", "disabled-state"] {
            let tool = mixed.find_tool(disabled_id).unwrap();
            assert!(!tool_is_enabled_effective(tool));
            assert_eq!(tool_read_state(tool), None);
            assert_eq!(tool_read_hint(tool), None);
            let status = tool_status_for(tool);
            assert_eq!(status.label, "已禁用");
            assert!(!status.is_ready);
            assert!(!status.needs_attention);
        }
        let spoofed = mixed.find_tool("spoofed").unwrap();
        assert_eq!(spoofed.state, "");
        assert!(!tool_status_for(spoofed).is_ready);

        let mut mixed_app = TestApp {
            workspace: Workspace::default(),
            route: "home".to_string(),
            snapshot: mixed_snapshot,
            events: Vec::new(),
        };
        mixed_app.workspace.set_pinned_quick_tools([
            "disabled-explicit".to_string(),
            "disabled-state".to_string(),
        ]);
        ctx.frame(&mut target, &mut mixed_app);
        assert!(has_text(&ctx, "8 个工具"));
        assert!(has_text(&ctx, "1 个就绪"));
        assert!(has_text(&ctx, "1 个读取中"));
        assert!(has_text(&ctx, "1 个可打开"));
        assert!(has_text(&ctx, "2 个工具需关注"));
        assert!(!has_text(&ctx, "不应显示"));
        assert!(
            node_of(&ctx, find_node(&ctx, Role::Button, "禁用覆盖工具（已禁用）"))
                .unwrap()
                .is_disabled()
        );
        assert!(
            node_of(&ctx, find_node(&ctx, Role::Button, "状态禁用工具（已禁用）"))
                .unwrap()
                .is_disabled()
        );

        mixed_app.route = "tools".to_string();
        ctx.frame(&mut target, &mut mixed_app);
        assert!(has_text(&ctx, "共 8 个工具"));
        assert!(has_role_label(&ctx, Role::RadioButton, "就绪 1"));
        assert!(has_role_label(&ctx, Role::RadioButton, "需关注 2"));
        assert!(has_text(&ctx, "请先完成授权步骤"));
        assert!(has_text(&ctx, "上次打开失败，点击重试"));
        assert!(!has_text(&ctx, "不应显示"));

        let action_btn = find_node(&ctx, Role::Button, "打开 操作工具");
        assert!(!node_of(&ctx, action_btn).unwrap().is_disabled());
        click_node(&mut ctx, &mut target, &mut mixed_app, action_btn);
        assert_eq!(
            mixed_app.events.pop(),
            Some(("navigate".to_string(), json!({ "id": "action" })))
        );

        let retry_btn = find_node(&ctx, Role::Button, "打开 重试工具（重试）");
        assert!(!node_of(&ctx, retry_btn).unwrap().is_disabled());
        click_node(&mut ctx, &mut target, &mut mixed_app, retry_btn);
        assert_eq!(
            mixed_app.events.pop(),
            Some(("navigate".to_string(), json!({ "id": "retry" })))
        );

        let ready_seg = find_node(&ctx, Role::RadioButton, "就绪 1");
        click_node(&mut ctx, &mut target, &mut mixed_app, ready_seg);
        assert!(has_role_label(&ctx, Role::Button, "打开 就绪工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 待检工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 读取工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 操作工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 重试工具（重试）"));
        assert!(!has_role_label(&ctx, Role::Button, "禁用覆盖工具（已禁用）"));

        let attention_seg = find_node(&ctx, Role::RadioButton, "需关注 2");
        click_node(&mut ctx, &mut target, &mut mixed_app, attention_seg);
        assert!(has_role_label(&ctx, Role::Button, "打开 操作工具"));
        assert!(has_role_label(&ctx, Role::Button, "打开 重试工具（重试）"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 就绪工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 待检工具"));
        assert!(!has_role_label(&ctx, Role::Button, "打开 读取工具"));
        assert!(!has_role_label(&ctx, Role::Button, "禁用覆盖工具（已禁用）"));

        // Fixtures without readState preserve all existing behavior.
        let legacy_snapshot = json!({
            "tools": [
                { "id": "legacy-ready", "title": "旧版就绪", "state": "ready" },
                { "id": "legacy-loading", "title": "旧版加载", "state": "loading" }
            ]
        });
        let legacy = SnapshotView::parse(&legacy_snapshot);
        assert!(!legacy.has_tool_read_states());
        assert_eq!(legacy.ready_tool_count(), 2);
        assert_eq!(tool_status_for(&legacy.tools[1]).label, "加载中");
        mixed_app.workspace = Workspace::default();
        mixed_app.snapshot = legacy_snapshot;
        mixed_app.route = "tools".to_string();
        ctx.frame(&mut target, &mut mixed_app);
        assert!(has_text(&ctx, "共 2 个工具 · 2 个就绪 · 0 个已收藏"));
        assert!(has_role_label(&ctx, Role::RadioButton, "就绪"));
        assert!(!has_role_label(&ctx, Role::RadioButton, "就绪 "));
    }
}
