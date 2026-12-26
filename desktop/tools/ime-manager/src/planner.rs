use crate::models::{
    InputMethodApplyResult, InputMethodConflict, InputMethodConflictKind, InputMethodPlan,
    InputMethodPlanDiff, InputMethodReadOptions, InputMethodSnapshot, SwitchHotkey, SwitchHotkeys,
};
use crate::tip::{MAX_ENABLED_COUNT, ParsedTipString};
use std::collections::HashSet;

pub trait InputMethodPlatform {
    fn is_supported(&self) -> bool;

    fn read_snapshot(&self, options: InputMethodReadOptions) -> anyhow::Result<InputMethodSnapshot>;

    fn enable(&self, tip_string: &str) -> anyhow::Result<()>;

    fn disable(&self, tip_string: &str) -> anyhow::Result<()>;

    fn write_enabled_order(&self, enabled_tip_strings: &[String]) -> anyhow::Result<()>;

    fn set_default(&self, tip_string: &str) -> anyhow::Result<()>;

    fn set_hotkeys(&self, hotkeys: SwitchHotkeys) -> anyhow::Result<()>;

    fn notify_changed(&self) -> anyhow::Result<()>;
}

pub struct InputMethodPlanner;

impl InputMethodPlanner {
    pub fn from_snapshot(snapshot: &InputMethodSnapshot) -> Result<InputMethodPlan, String> {
        let mut enabled = Vec::with_capacity(snapshot.enabled.len());
        for item in &snapshot.enabled {
            enabled.push(ParsedTipString::require_canonical(&item.tip_string)?);
        }

        let mut default_tip = match snapshot.default_tip_string.as_deref() {
            Some(raw) if !raw.trim().is_empty() => ParsedTipString::require_canonical(raw)?,
            _ => enabled.first().cloned().unwrap_or_default(),
        };

        if !enabled.is_empty()
            && !enabled
                .iter()
                .any(|item| item.eq_ignore_ascii_case(&default_tip))
        {
            default_tip = enabled[0].clone();
        }

        Ok(InputMethodPlan {
            enabled_tip_strings: enabled,
            default_tip_string: default_tip,
            hotkeys: snapshot.hotkeys,
        })
    }

    pub fn add(
        plan: &InputMethodPlan,
        tip_string: &str,
        catalog: &HashSet<String>,
    ) -> Result<InputMethodPlan, String> {
        let canonical = require_known(tip_string, catalog)?;
        if contains_ignore_case(&plan.enabled_tip_strings, &canonical) {
            return Ok(plan.clone());
        }

        let mut enabled = plan.enabled_tip_strings.clone();
        enabled.push(canonical.clone());
        let default_tip = if plan.default_tip_string.trim().is_empty() {
            canonical
        } else {
            plan.default_tip_string.clone()
        };
        let next = InputMethodPlan {
            enabled_tip_strings: enabled,
            default_tip_string: default_tip,
            hotkeys: plan.hotkeys,
        };
        Self::validate(&next, catalog)?;
        Ok(next)
    }

    pub fn remove(
        plan: &InputMethodPlan,
        tip_string: &str,
        catalog: &HashSet<String>,
    ) -> Result<InputMethodPlan, String> {
        let canonical = ParsedTipString::require_canonical(tip_string)?;
        let enabled: Vec<String> = plan
            .enabled_tip_strings
            .iter()
            .filter(|item| !item.eq_ignore_ascii_case(&canonical))
            .cloned()
            .collect();
        if enabled.len() == plan.enabled_tip_strings.len() {
            return Ok(plan.clone());
        }
        if enabled.is_empty() {
            return Err("至少保留一种输入法，避免系统无法输入。".to_owned());
        }

        let default_tip = if contains_ignore_case(&enabled, &plan.default_tip_string) {
            plan.default_tip_string.clone()
        } else {
            enabled[0].clone()
        };
        let next = InputMethodPlan {
            enabled_tip_strings: enabled,
            default_tip_string: default_tip,
            hotkeys: plan.hotkeys,
        };
        Self::validate(&next, catalog)?;
        Ok(next)
    }

    pub fn move_item(
        plan: &InputMethodPlan,
        tip_string: &str,
        offset: isize,
        catalog: &HashSet<String>,
    ) -> Result<InputMethodPlan, String> {
        if offset == 0 {
            return Ok(plan.clone());
        }

        let canonical = ParsedTipString::require_canonical(tip_string)?;
        let mut enabled = plan.enabled_tip_strings.clone();
        let Some(index) = enabled
            .iter()
            .position(|item| item.eq_ignore_ascii_case(&canonical))
        else {
            return Err("只能调整已启用输入法的顺序。".to_owned());
        };

        let target = index as isize + offset;
        if target < 0 || target >= enabled.len() as isize {
            return Ok(plan.clone());
        }
        let item = enabled.remove(index);
        enabled.insert(target as usize, item);
        let next = InputMethodPlan {
            enabled_tip_strings: enabled,
            default_tip_string: plan.default_tip_string.clone(),
            hotkeys: plan.hotkeys,
        };
        Self::validate(&next, catalog)?;
        Ok(next)
    }

    pub fn set_default(
        plan: &InputMethodPlan,
        tip_string: &str,
        catalog: &HashSet<String>,
    ) -> Result<InputMethodPlan, String> {
        let canonical = require_known(tip_string, catalog)?;
        if !contains_ignore_case(&plan.enabled_tip_strings, &canonical) {
            return Err("只能把已启用的输入法设为默认。".to_owned());
        }
        let next = InputMethodPlan {
            enabled_tip_strings: plan.enabled_tip_strings.clone(),
            default_tip_string: canonical,
            hotkeys: plan.hotkeys,
        };
        Self::validate(&next, catalog)?;
        Ok(next)
    }

    pub fn set_hotkeys(
        plan: &InputMethodPlan,
        hotkeys: SwitchHotkeys,
        catalog: &HashSet<String>,
    ) -> Result<InputMethodPlan, String> {
        let next = InputMethodPlan {
            enabled_tip_strings: plan.enabled_tip_strings.clone(),
            default_tip_string: plan.default_tip_string.clone(),
            hotkeys,
        };
        Self::validate(&next, catalog)?;
        Ok(next)
    }

    pub fn validate(plan: &InputMethodPlan, catalog: &HashSet<String>) -> Result<(), String> {
        if plan.enabled_tip_strings.is_empty() {
            return Err("至少保留一种输入法，避免系统无法输入。".to_owned());
        }
        if plan.enabled_tip_strings.len() > MAX_ENABLED_COUNT {
            return Err(format!("最多启用 {MAX_ENABLED_COUNT} 种输入法。"));
        }

        let mut seen = HashSet::new();
        for tip in &plan.enabled_tip_strings {
            let canonical = require_known(tip, catalog)?;
            if !seen.insert(canonical.to_ascii_uppercase()) {
                return Err(format!("输入法列表包含重复项：{canonical}"));
            }
        }

        let default_tip = require_known(&plan.default_tip_string, catalog)?;
        if !seen.contains(&default_tip.to_ascii_uppercase()) {
            return Err("默认输入法必须位于已启用列表中。".to_owned());
        }

        Ok(())
    }

    pub fn diff(current: &InputMethodPlan, desired: &InputMethodPlan) -> InputMethodPlanDiff {
        let current_set: HashSet<String> = current
            .enabled_tip_strings
            .iter()
            .map(|s| s.to_ascii_uppercase())
            .collect();
        let desired_set: HashSet<String> = desired
            .enabled_tip_strings
            .iter()
            .map(|s| s.to_ascii_uppercase())
            .collect();

        let added: Vec<String> = desired
            .enabled_tip_strings
            .iter()
            .filter(|item| !current_set.contains(&item.to_ascii_uppercase()))
            .filter_map(|item| ParsedTipString::try_parse(item).map(|p| p.canonical))
            .collect();
        let removed: Vec<String> = current
            .enabled_tip_strings
            .iter()
            .filter(|item| !desired_set.contains(&item.to_ascii_uppercase()))
            .filter_map(|item| ParsedTipString::try_parse(item).map(|p| p.canonical))
            .collect();

        let order_changed = added.is_empty()
            && removed.is_empty()
            && (current.enabled_tip_strings.len() != desired.enabled_tip_strings.len()
                || current
                    .enabled_tip_strings
                    .iter()
                    .zip(&desired.enabled_tip_strings)
                    .any(|(a, b)| !a.eq_ignore_ascii_case(b)));

        let default_changed = !current
            .default_tip_string
            .eq_ignore_ascii_case(&desired.default_tip_string);
        let hotkeys_changed = current.hotkeys != desired.hotkeys;

        InputMethodPlanDiff {
            added,
            removed,
            order_changed,
            default_changed,
            hotkeys_changed,
        }
    }

    pub fn catalog_set(snapshot: &InputMethodSnapshot) -> HashSet<String> {
        let mut set = HashSet::new();
        for item in snapshot.enabled.iter().chain(&snapshot.available) {
            if let Some(parsed) = ParsedTipString::try_parse(&item.tip_string) {
                set.insert(parsed.canonical.to_ascii_uppercase());
            }
        }
        set
    }

    pub fn detect_conflicts(
        snapshot: &InputMethodSnapshot,
        win_space_task_installed: Option<bool>,
    ) -> Vec<InputMethodConflict> {
        let mut conflicts = Vec::new();
        if !snapshot.platform.eq_ignore_ascii_case("windows") {
            return conflicts;
        }

        if snapshot.enabled.is_empty() {
            conflicts.push(InputMethodConflict {
                kind: InputMethodConflictKind::EmptyEnabled,
                severity: "error".to_owned(),
                message: "当前没有已启用的输入法，至少需要保留一种。".to_owned(),
                tip_string: None,
            });
        }

        let mut seen = HashSet::new();
        for item in &snapshot.enabled {
            let key = item.tip_string.to_ascii_uppercase();
            if !seen.insert(key) {
                conflicts.push(InputMethodConflict {
                    kind: InputMethodConflictKind::DuplicateTip,
                    severity: "error".to_owned(),
                    message: format!("已启用列表中存在重复输入法：{}", item.tip_string),
                    tip_string: Some(item.tip_string.clone()),
                });
            }
            if item.display_name == "未知输入法" || item.display_name == "未知键盘布局" {
                conflicts.push(InputMethodConflict {
                    kind: InputMethodConflictKind::UninstalledEnabled,
                    severity: "warning".to_owned(),
                    message: format!(
                        "已启用项 {} 未在系统注册目录中找到对应信息。",
                        item.tip_string
                    ),
                    tip_string: Some(item.tip_string.clone()),
                });
            }
        }

        if !snapshot.enabled.is_empty() {
            let default_ok = snapshot
                .default_tip_string
                .as_deref()
                .is_some_and(|def| snapshot.enabled.iter().any(|e| e.tip_string.eq_ignore_ascii_case(def)));
            if !default_ok {
                conflicts.push(InputMethodConflict {
                    kind: InputMethodConflictKind::DefaultNotEnabled,
                    severity: "warning".to_owned(),
                    message: "默认输入法不在当前已启用列表中，建议重新指定。".to_owned(),
                    tip_string: snapshot.default_tip_string.clone(),
                });
            }
        }

        if snapshot.hotkeys.language_hotkey != SwitchHotkey::NotAssigned
            && snapshot.hotkeys.language_hotkey == snapshot.hotkeys.layout_hotkey
        {
            conflicts.push(InputMethodConflict {
                kind: InputMethodConflictKind::HotkeyDuplicate,
                severity: "warning".to_owned(),
                message: format!(
                    "语言切换和布局切换均绑定为「{}」，可能导致切换冲突。",
                    snapshot.hotkeys.language_hotkey.label()
                ),
                tip_string: None,
            });
        }

        if snapshot.win_space_maps_to_shift && win_space_task_installed == Some(false) {
            conflicts.push(InputMethodConflict {
                kind: InputMethodConflictKind::WinSpaceTaskNotInstalled,
                severity: "warning".to_owned(),
                message: "已开启 Win+Space 映射为 Shift，但尚未检测到受保护重映射任务注册。".to_owned(),
                tip_string: None,
            });
        }

        conflicts
    }
}

/// Preserves previously managed items that are still installed in the catalog,
/// keeping unchecked items visible after apply.
pub fn merge_managed_tip_strings<'a>(
    persisted_tips: impl IntoIterator<Item = &'a str>,
    visible_tips: impl IntoIterator<Item = &'a str>,
    enabled_tips: impl IntoIterator<Item = &'a str>,
    catalog: &HashSet<String>,
) -> Vec<String> {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for tip in persisted_tips
        .into_iter()
        .chain(visible_tips)
        .chain(enabled_tips)
    {
        if let Some(parsed) = ParsedTipString::try_parse(tip) {
            let key = parsed.canonical.to_ascii_uppercase();
            if catalog.contains(&key) && seen.insert(key) {
                merged.push(parsed.canonical);
            }
        }
    }
    merged
}

pub struct InputMethodCatalog<'a, P: InputMethodPlatform> {
    platform: &'a P,
}

impl<'a, P: InputMethodPlatform> InputMethodCatalog<'a, P> {
    pub fn new(platform: &'a P) -> Self {
        Self { platform }
    }

    pub fn read(
        &self,
        options: InputMethodReadOptions,
    ) -> anyhow::Result<InputMethodSnapshot> {
        if !self.platform.is_supported() {
            return Ok(InputMethodSnapshot::unsupported());
        }
        self.platform.read_snapshot(options)
    }

    pub fn apply<B, S>(
        &self,
        plan: &InputMethodPlan,
        options: InputMethodReadOptions,
        expected: Option<&InputMethodPlan>,
        before_mutate: Option<B>,
        persist_settings: Option<S>,
    ) -> anyhow::Result<InputMethodApplyResult>
    where
        B: FnOnce(&InputMethodSnapshot, &InputMethodPlan) -> anyhow::Result<()>,
        S: FnOnce() -> anyhow::Result<()>,
    {
        if !self.platform.is_supported() {
            anyhow::bail!("输入法管理器仅支持 Windows。");
        }

        let current_snapshot = self.platform.read_snapshot(options)?;
        let mut catalog = InputMethodPlanner::catalog_set(&current_snapshot);
        for tip in &plan.enabled_tip_strings {
            let canonical = ParsedTipString::require_canonical(tip)
                .map_err(|msg| anyhow::anyhow!(msg))?;
            catalog.insert(canonical.to_ascii_uppercase());
        }

        InputMethodPlanner::validate(plan, &catalog).map_err(|msg| anyhow::anyhow!(msg))?;
        let current_plan = InputMethodPlanner::from_snapshot(&current_snapshot)
            .map_err(|msg| anyhow::anyhow!(msg))?;

        if let Some(expected_plan) = expected
            && InputMethodPlanner::diff(expected_plan, &current_plan).has_changes()
        {
            anyhow::bail!("Windows 输入法列表已更改，请刷新后重新应用。");
        }

        let diff = InputMethodPlanner::diff(&current_plan, plan);
        if !diff.has_changes() {
            if let Some(persist) = persist_settings {
                if let Some(backup) = before_mutate {
                    backup(&current_snapshot, &current_plan)?;
                }
                persist()?;
            }
            return Ok(InputMethodApplyResult {
                snapshot: current_snapshot,
                diff,
            });
        }

        if let Some(backup) = before_mutate {
            backup(&current_snapshot, &current_plan)?;
        }

        let mut attempted_additions: Vec<String> = Vec::new();
        let outcome: anyhow::Result<()> = (|| {
            for tip in &diff.added {
                attempted_additions.push(tip.clone());
                self.platform.enable(tip)?;
            }
            for tip in &diff.removed {
                self.platform.disable(tip)?;
            }
            if !diff.added.is_empty() || !diff.removed.is_empty() || diff.order_changed {
                self.platform
                    .write_enabled_order(&plan.enabled_tip_strings)?;
            }
            if diff.default_changed || !diff.added.is_empty() || !diff.removed.is_empty() {
                self.platform.set_default(&plan.default_tip_string)?;
            }
            if diff.hotkeys_changed {
                self.platform.set_hotkeys(plan.hotkeys)?;
            }
            self.platform.notify_changed()?;
            if let Some(persist) = persist_settings {
                persist()?;
            }
            Ok(())
        })();

        if let Err(err) = outcome {
            let restore_failures = self.restore(&current_plan, &attempted_additions);
            if !restore_failures.is_empty() {
                anyhow::bail!(
                    "应用输入法设置失败：{err}；恢复原列表也失败：{}",
                    restore_failures.join("；")
                );
            }
            anyhow::bail!("应用输入法设置失败，已尝试恢复原列表：{err}");
        }

        let updated_snapshot = self.platform.read_snapshot(options)?;
        Ok(InputMethodApplyResult {
            snapshot: updated_snapshot,
            diff,
        })
    }

    fn restore(&self, original: &InputMethodPlan, additions: &[String]) -> Vec<String> {
        let mut failures = Vec::new();
        let mut attempt = |res: anyhow::Result<()>| {
            if let Err(err) = res {
                failures.push(err.to_string());
            }
        };

        for tip in &original.enabled_tip_strings {
            attempt(self.platform.enable(tip));
        }
        // Restore the old default before asking Windows to remove a newly selected default.
        attempt(self.platform.set_default(&original.default_tip_string));
        for tip in additions {
            attempt(self.platform.disable(tip));
        }
        attempt(
            self.platform
                .write_enabled_order(&original.enabled_tip_strings),
        );
        attempt(self.platform.set_hotkeys(original.hotkeys));
        attempt(self.platform.notify_changed());
        failures
    }
}

fn contains_ignore_case(items: &[String], needle: &str) -> bool {
    items.iter().any(|item| item.eq_ignore_ascii_case(needle))
}

fn require_known(tip_string: &str, catalog: &HashSet<String>) -> Result<String, String> {
    let canonical = ParsedTipString::require_canonical(tip_string)?;
    if !catalog.contains(&canonical.to_ascii_uppercase()) {
        return Err(format!("系统未安装该输入法：{canonical}"));
    }
    Ok(canonical)
}
