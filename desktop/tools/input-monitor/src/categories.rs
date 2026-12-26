//! Process/bundle category classification and privacy-preserving key buckets.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::models::AppCategory;

pub const BUILTIN_RULES: &[(&[&str], AppCategory)] = &[
    (
        &[
            "xcode",
            "vscode",
            "jetbrains",
            "idea",
            "devenv",
            "visualstudio",
            "rider",
            "terminal",
            "iterm",
            "windows terminal",
            "wt.exe",
            "sublime",
            "emacs",
            "vim",
            "neovim",
            "android.studio",
            "cursor",
            "trae",
            "codebuddy",
            "notepad++",
            "postman",
            "docker",
            "zed",
            "fleet",
            "gitkraken",
            "dash",
        ],
        AppCategory::Development,
    ),
    (
        &[
            "safari",
            "chrome",
            "firefox",
            "msedge",
            "edge",
            "arc",
            "brave",
            "opera",
            "vivaldi",
            "orion",
            "chromium",
            "qqbrowser",
            "sogou",
            "iexplore",
        ],
        AppCategory::Browser,
    ),
    (
        &[
            "pages", "numbers", "keynote", "winword", "excel", "powerpnt", "office", "wps",
            "notion", "obsidian", "typora", "feishu", "lark", "dingtalk", "youdao", "outlook",
            "olk.exe", "mail",
        ],
        AppCategory::Office,
    ),
    (
        &[
            "photoshop",
            "figma",
            "sketch",
            "illustrator",
            "affinity",
            "blender",
            "canva",
            "pixelmator",
            "premiere",
            "aftereffects",
            "davinci",
        ],
        AppCategory::Design,
    ),
    (
        &[
            "wechat",
            "weixin",
            "qq",
            "telegram",
            "discord",
            "slack",
            "whatsapp",
            "wxwork",
            "wecom",
            "xiaohongshu",
            "weibo",
        ],
        AppCategory::Social,
    ),
    (
        &[
            "spotify",
            "neteasemusic",
            "qqmusic",
            "vlc",
            "bilibili",
            "youtube",
            "potplayer",
            "cloudmusic",
            "douyin",
            "tiktok",
        ],
        AppCategory::Media,
    ),
];

/// Thread-safe category mapper with built-in rules and case-insensitive user overrides.
#[derive(Debug, Clone, Default)]
pub struct AppCategoryMap {
    overrides: Arc<Mutex<BTreeMap<String, AppCategory>>>,
}

impl AppCategoryMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn overrides(&self) -> BTreeMap<String, AppCategory> {
        self.overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn replace_overrides(&self, next: &BTreeMap<String, AppCategory>) {
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        for (key, category) in next {
            let normalized = key.trim().to_lowercase();
            if !normalized.is_empty() {
                guard.insert(normalized, *category);
            }
        }
    }

    pub fn category_for(&self, bundle_id: &str) -> AppCategory {
        let id = bundle_id.trim().to_lowercase();
        {
            let guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(category) = guard.get(&id) {
                return *category;
            }
        }
        for &(keywords, category) in BUILTIN_RULES {
            if keywords.iter().any(|keyword| id.contains(keyword)) {
                return category;
            }
        }
        AppCategory::Other
    }

    pub fn set_override(&self, bundle_id: &str, category: Option<AppCategory>) {
        let id = bundle_id.trim().to_lowercase();
        if id.is_empty() {
            return;
        }
        let mut guard = self.overrides.lock().unwrap_or_else(|e| e.into_inner());
        match category {
            Some(cat) => {
                guard.insert(id, cat);
            }
            None => {
                guard.remove(&id);
            }
        }
    }
}

/// Coarse key groups stored instead of raw virtual-key codes or typed characters.
pub mod key_buckets {
    pub const LETTER: &str = "字母";
    pub const DIGIT: &str = "数字";
    pub const SYMBOL: &str = "符号";
    pub const WHITESPACE: &str = "空格与换行";
    pub const EDITING: &str = "编辑键";
    pub const NAVIGATION: &str = "导航键";
    pub const MODIFIER: &str = "修饰键";
    pub const FUNCTION: &str = "功能键";
    pub const OTHER: &str = "其他按键";

    /// Maps a Windows virtual-key code onto its coarse display bucket.
    pub const fn for_vk(key_code: Option<i64>) -> &'static str {
        match key_code {
            Some(0x41..=0x5A) => LETTER,
            Some(0x30..=0x39 | 0x60..=0x69) => DIGIT,
            Some(0x20 | 0x0D | 0x09) => WHITESPACE,
            Some(0x08 | 0x2E | 0x2D) => EDITING,
            Some(0x21..=0x28) => NAVIGATION,
            Some(0x10 | 0x11 | 0x12 | 0x14 | 0x5B | 0x5C | 0xA0..=0xA5) => MODIFIER,
            Some(0x70..=0x87) => FUNCTION,
            Some(0xBA..=0xC0 | 0xDB..=0xDF | 0x6A..=0x6F) => SYMBOL,
            _ => OTHER,
        }
    }
}
