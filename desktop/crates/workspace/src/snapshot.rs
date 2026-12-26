use std::collections::HashSet;

use cpui::{IconName, Tone};
use serde_json::Value;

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
                        Some(ToolEntry {
                            id,
                            title,
                            description: read_str(m.get("description")).trim().to_string(),
                            category: read_str(m.get("category")).trim().to_string(),
                            state: read_str(m.get("state")).trim().to_string(),
                            favorite: m.get("favorite").and_then(Value::as_bool).unwrap_or(false),
                            enabled: m.get("enabled").and_then(Value::as_bool),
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

pub(crate) fn tool_status_for(tool: &ToolEntry) -> ToolStatusInfo {
    if tool.enabled == Some(false) {
        return ToolStatusInfo {
            label: "已禁用".to_string(),
            tone: Tone::Neutral,
            is_ready: false,
            needs_attention: false,
        };
    }
    tool_status(&tool.state)
}

pub(crate) fn tool_status(raw: &str) -> ToolStatusInfo {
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
                _ => "降级",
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
    let raw_state = normalize_search(&tool.state);

    let words: Vec<&str> = phrase.split(' ').filter(|w| !w.is_empty()).collect();
    let haystack = [
        title.as_str(),
        id.as_str(),
        description.as_str(),
        category.as_str(),
        status.as_str(),
        raw_state.as_str(),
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
        "diagnostics" => "诊断",
        "logs" => "运行日志",
        "palette" => "命令面板",
        "shortcuts" => "快捷键",
        "modules" => "模块管理",
        "services" => "后台服务",
        "packages" => "工具包",
        "permissions" => "权限",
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
