//! Data-driven tray menu model, validation, command-ID compilation, and Win32 popup rendering.

use crate::error::PlatformError;
use crate::wide::has_interior_nul;

/// First Win32 command ID allocated to tray menu items (matches `WindowsTrayService.cs`).
pub const FIRST_MENU_COMMAND_ID: u32 = 1000;
const MAX_COMMAND_COUNT: usize = 60_000;
const MAX_MENU_DEPTH: usize = 8;

/// Declarative tray menu node supplied by the Rust core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayMenuItem {
    /// Clickable leaf command emitted as its `id` string to the tray action callback.
    Action {
        id: String,
        label: String,
        enabled: bool,
        checked: bool,
        default: bool,
        separator_before: bool,
    },
    /// Nested popup submenu.
    Submenu {
        label: String,
        enabled: bool,
        separator_before: bool,
        items: Vec<TrayMenuItem>,
    },
    /// Horizontal divider line.
    Separator,
}

impl TrayMenuItem {
    /// Creates an enabled, unchecked action item.
    pub fn action(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Action {
            id: id.into(),
            label: label.into(),
            enabled: true,
            checked: false,
            default: false,
            separator_before: false,
        }
    }

    /// Creates a checkable toggle action item.
    pub fn toggle(id: impl Into<String>, label: impl Into<String>, checked: bool) -> Self {
        Self::Action {
            id: id.into(),
            label: label.into(),
            enabled: true,
            checked,
            default: false,
            separator_before: false,
        }
    }

    /// Creates a nested submenu node.
    pub fn submenu(label: impl Into<String>, items: Vec<TrayMenuItem>) -> Self {
        Self::Submenu {
            label: label.into(),
            enabled: true,
            separator_before: false,
            items,
        }
    }

    /// Creates a separator entry.
    pub fn separator() -> Self {
        Self::Separator
    }

    /// Sets whether an action is the default left-click item.
    pub fn with_default(mut self, is_default: bool) -> Self {
        if let Self::Action { default, .. } = &mut self {
            *default = is_default;
        }
        self
    }

    /// Sets whether an action or submenu is enabled.
    pub fn with_enabled(mut self, is_enabled: bool) -> Self {
        match &mut self {
            Self::Action { enabled, .. } | Self::Submenu { enabled, .. } => {
                *enabled = is_enabled;
            }
            Self::Separator => {}
        }
        self
    }

    /// Sets whether an action displays a checkmark.
    pub fn with_checked(mut self, is_checked: bool) -> Self {
        if let Self::Action { checked, .. } = &mut self {
            *checked = is_checked;
        }
        self
    }

    /// Inserts a horizontal separator immediately before this item.
    pub fn with_separator_before(mut self, before: bool) -> Self {
        match &mut self {
            Self::Action {
                separator_before, ..
            }
            | Self::Submenu {
                separator_before, ..
            } => {
                *separator_before = before;
            }
            Self::Separator => {}
        }
        self
    }
}

/// Default menu used by [`crate::start_tray`]: show, palette, controls, and exit.
pub fn default_tray_menu() -> Vec<TrayMenuItem> {
    vec![
        TrayMenuItem::action("show", "Show MyPowerTools").with_default(true),
        TrayMenuItem::action("palette", "Command Palette"),
        TrayMenuItem::action("controls", "Controls").with_separator_before(true),
        TrayMenuItem::action("quit", "Exit MyPowerTools").with_separator_before(true),
    ]
}

/// Compiled command lookup table produced from a declarative [`TrayMenuItem`] slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledMenu {
    commands: Vec<String>,
    default_action_id: Option<String>,
}

impl CompiledMenu {
    /// Validates and compiles `items` into sequential Win32 command IDs.
    pub fn compile(items: &[TrayMenuItem]) -> Result<Self, PlatformError> {
        let mut commands = Vec::new();
        let mut first_top_level_enabled = None;
        let mut explicit_default = None;

        collect_items(
            items,
            0,
            true,
            &mut commands,
            &mut first_top_level_enabled,
            &mut explicit_default,
        )?;

        Ok(Self {
            commands,
            default_action_id: explicit_default.or(first_top_level_enabled),
        })
    }

    /// Resolves a Win32 command ID (from `TrackPopupMenu` or `WM_COMMAND`) back to its action ID.
    pub fn action_for_command(&self, command_id: u32) -> Option<&str> {
        let index = command_id.checked_sub(FIRST_MENU_COMMAND_ID)? as usize;
        self.commands.get(index).map(String::as_str)
    }

    /// Returns the action ID triggered on tray icon left-click / double-click / Enter.
    pub fn default_action_id(&self) -> Option<&str> {
        self.default_action_id.as_deref()
    }

    /// Returns the total number of clickable leaf commands.
    pub fn command_count(&self) -> usize {
        self.commands.len()
    }
}

fn collect_items(
    items: &[TrayMenuItem],
    depth: usize,
    parent_enabled: bool,
    commands: &mut Vec<String>,
    first_top_level_enabled: &mut Option<String>,
    explicit_default: &mut Option<String>,
) -> Result<(), PlatformError> {
    if depth > MAX_MENU_DEPTH {
        return Err(PlatformError::Validation(format!(
            "Tray menu nesting exceeds maximum depth of {MAX_MENU_DEPTH}."
        )));
    }

    for item in items {
        match item {
            TrayMenuItem::Action {
                id,
                label,
                enabled,
                default,
                ..
            } => {
                if id.trim().is_empty() {
                    return Err(PlatformError::Validation(
                        "Tray menu action id must not be empty.".to_owned(),
                    ));
                }
                if has_interior_nul(id) || has_interior_nul(label) {
                    return Err(PlatformError::Validation(
                        "Tray menu strings must not contain NUL characters.".to_owned(),
                    ));
                }
                if commands.len() >= MAX_COMMAND_COUNT {
                    return Err(PlatformError::Validation(format!(
                        "Tray menu exceeds maximum of {MAX_COMMAND_COUNT} commands."
                    )));
                }
                commands.push(id.clone());
                if parent_enabled && *enabled {
                    if *default && explicit_default.is_none() {
                        *explicit_default = Some(id.clone());
                    }
                    if depth == 0 && first_top_level_enabled.is_none() {
                        *first_top_level_enabled = Some(id.clone());
                    }
                }
            }
            TrayMenuItem::Submenu {
                label,
                enabled,
                items,
                ..
            } => {
                if has_interior_nul(label) {
                    return Err(PlatformError::Validation(
                        "Tray submenu label must not contain NUL characters.".to_owned(),
                    ));
                }
                collect_items(
                    items,
                    depth + 1,
                    parent_enabled && *enabled,
                    commands,
                    first_top_level_enabled,
                    explicit_default,
                )?;
            }
            TrayMenuItem::Separator => {}
        }
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn build_popup_menu(
    items: &[TrayMenuItem],
) -> Result<(windows_sys::Win32::UI::WindowsAndMessaging::HMENU, CompiledMenu), PlatformError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, DestroyMenu};

    let compiled = CompiledMenu::compile(items)?;
    let root = unsafe { CreatePopupMenu() };
    if root.is_null() {
        return Err(PlatformError::os("CreatePopupMenu", unsafe {
            GetLastError()
        }));
    }

    let mut next_command_id = FIRST_MENU_COMMAND_ID;
    let mut default_command_id = None;
    let mut first_top_enabled_command_id = None;

    if let Err(err) = populate_menu(
        root,
        items,
        0,
        true,
        &mut next_command_id,
        &mut first_top_enabled_command_id,
        &mut default_command_id,
    ) {
        unsafe {
            DestroyMenu(root);
        }
        return Err(err);
    }

    if let Some(def_id) = default_command_id.or(first_top_enabled_command_id) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetMenuDefaultItem(root, def_id, 0);
        }
    }

    Ok((root, compiled))
}

#[cfg(windows)]
fn populate_menu(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    items: &[TrayMenuItem],
    depth: usize,
    parent_enabled: bool,
    next_command_id: &mut u32,
    first_top_enabled_command_id: &mut Option<u32>,
    default_command_id: &mut Option<u32>,
) -> Result<(), PlatformError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR,
        MF_STRING,
    };
    use crate::wide::to_wide_null;

    for item in items {
        match item {
            TrayMenuItem::Separator => {
                let ok = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null()) };
                if ok == 0 {
                    return Err(PlatformError::os("AppendMenuW(separator)", unsafe {
                        GetLastError()
                    }));
                }
            }
            TrayMenuItem::Action {
                label,
                enabled,
                checked,
                default,
                separator_before,
                ..
            } => {
                if *separator_before {
                    let ok = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null()) };
                    if ok == 0 {
                        return Err(PlatformError::os("AppendMenuW(separator)", unsafe {
                            GetLastError()
                        }));
                    }
                }
                let mut flags = MF_STRING;
                if !*enabled {
                    flags |= MF_GRAYED;
                }
                if *checked {
                    flags |= MF_CHECKED;
                }
                let cmd_id = *next_command_id;
                *next_command_id += 1;
                let wide_label = to_wide_null(label);
                let ok =
                    unsafe { AppendMenuW(menu, flags, cmd_id as usize, wide_label.as_ptr()) };
                if ok == 0 {
                    return Err(PlatformError::os("AppendMenuW(action)", unsafe {
                        GetLastError()
                    }));
                }
                if parent_enabled && *enabled {
                    if *default && default_command_id.is_none() {
                        *default_command_id = Some(cmd_id);
                    }
                    if depth == 0 && first_top_enabled_command_id.is_none() {
                        *first_top_enabled_command_id = Some(cmd_id);
                    }
                }
            }
            TrayMenuItem::Submenu {
                label,
                enabled,
                separator_before,
                items: child_items,
            } => {
                if *separator_before {
                    let ok = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null()) };
                    if ok == 0 {
                        return Err(PlatformError::os("AppendMenuW(separator)", unsafe {
                            GetLastError()
                        }));
                    }
                }
                let submenu = unsafe { CreatePopupMenu() };
                if submenu.is_null() {
                    return Err(PlatformError::os("CreatePopupMenu(submenu)", unsafe {
                        GetLastError()
                    }));
                }
                if let Err(err) = populate_menu(
                    submenu,
                    child_items,
                    depth + 1,
                    parent_enabled && *enabled,
                    next_command_id,
                    first_top_enabled_command_id,
                    default_command_id,
                ) {
                    unsafe {
                        DestroyMenu(submenu);
                    }
                    return Err(err);
                }
                let mut flags = MF_POPUP;
                if !*enabled {
                    flags |= MF_GRAYED;
                }
                let wide_label = to_wide_null(label);
                let ok =
                    unsafe { AppendMenuW(menu, flags, submenu as usize, wide_label.as_ptr()) };
                if ok == 0 {
                    let err = PlatformError::os("AppendMenuW(submenu)", unsafe {
                        GetLastError()
                    });
                    unsafe {
                        DestroyMenu(submenu);
                    }
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_menu_contains_show_palette_controls_and_quit() {
        let compiled = CompiledMenu::compile(&default_tray_menu()).expect("default menu compiles");
        assert_eq!(compiled.command_count(), 4);
        assert_eq!(compiled.default_action_id(), Some("show"));
        assert_eq!(compiled.action_for_command(FIRST_MENU_COMMAND_ID), Some("show"));
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 1),
            Some("palette")
        );
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 2),
            Some("controls")
        );
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 3),
            Some("quit")
        );
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 4),
            None
        );
    }

    #[test]
    fn nested_submenu_assigns_sequential_ids_and_honors_enabled_default() {
        let menu = vec![
            TrayMenuItem::action("disabled-first", "Disabled")
                .with_enabled(false)
                .with_default(true),
            TrayMenuItem::submenu(
                "Controls",
                vec![
                    TrayMenuItem::toggle("ctrl.autostart", "Start at sign-in", true),
                    TrayMenuItem::separator(),
                    TrayMenuItem::action("ctrl.refresh", "Refresh").with_default(true),
                ],
            ),
            TrayMenuItem::action("quit", "Exit").with_separator_before(true),
        ];

        let compiled = CompiledMenu::compile(&menu).expect("nested menu compiles");
        assert_eq!(compiled.command_count(), 4);
        assert_eq!(compiled.default_action_id(), Some("ctrl.refresh"));
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 1),
            Some("ctrl.autostart")
        );
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 2),
            Some("ctrl.refresh")
        );
        assert_eq!(
            compiled.action_for_command(FIRST_MENU_COMMAND_ID + 3),
            Some("quit")
        );
    }

    #[test]
    fn validation_rejects_empty_ids_nuls_and_deep_nesting() {
        assert!(CompiledMenu::compile(&[TrayMenuItem::action("   ", "Bad")]).is_err());
        assert!(CompiledMenu::compile(&[TrayMenuItem::action("a\0b", "Bad")]).is_err());
        assert!(CompiledMenu::compile(&[TrayMenuItem::action("ok", "a\0b")]).is_err());

        let mut deep = vec![TrayMenuItem::action("leaf", "Leaf")];
        for i in 0..=MAX_MENU_DEPTH {
            deep = vec![TrayMenuItem::submenu(format!("L{i}"), deep)];
        }
        assert!(CompiledMenu::compile(&deep).is_err());
    }

    #[test]
    fn disabled_submenu_default_action_is_not_selected() {
        let menu = vec![
            TrayMenuItem::submenu(
                "Unavailable",
                vec![TrayMenuItem::action("child.default", "Child").with_default(true)],
            )
            .with_enabled(false),
            TrayMenuItem::action("show", "Show"),
        ];

        let compiled = CompiledMenu::compile(&menu).expect("menu compiles");
        assert_eq!(compiled.default_action_id(), Some("show"));
    }
}
