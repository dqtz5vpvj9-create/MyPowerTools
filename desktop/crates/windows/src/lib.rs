//! Native Windows platform layer for the non-elevated MyPowerTools Rust background core.
//!
//! This crate ports the desktop host primitives from `src/MyPowerTools.Platform.Windows`,
//! `src/MyPowerTools.Ipc.Shared/MptNamedPipePolicy.cs`,
//! `src/MyPowerTools.Abstractions/ToolActivationContracts.cs`, and
//! `src/MyPowerTools.Shell.Avalonia/Services/ShellActivationService.cs` directly onto
//! `windows-sys` 0.61 with **zero .NET runtime dependency**.
//!
//! # Integration Guide
//!
//! 1. **System tray & non-blocking RAII shutdown**
//!    ```no_run
//!    use mpt_windows::{HotkeyBinding, TrayMenuItem, start_tray};
//!
//!    let tray = start_tray(|event| match event.as_str() {
//!        "show" => { /* present main UI window */ }
//!        "palette" => { /* toggle command palette */ }
//!        "controls" => { /* open quick controls */ }
//!        "quit" => { /* initiate core shutdown */ }
//!        other => { /* handle dynamic menu or hotkey:<id> actions */ }
//!    })?;
//!
//!    // Push data-driven menu updates (supports nested submenus, toggles, separators, disabled items).
//!    tray.set_menu(vec![
//!        TrayMenuItem::action("show", "Show MyPowerTools").with_default(true),
//!        TrayMenuItem::action("palette", "Command Palette"),
//!        TrayMenuItem::submenu("Controls", vec![
//!            TrayMenuItem::toggle("ctrl.autostart", "Start at sign-in", true),
//!        ]).with_separator_before(true),
//!        TrayMenuItem::action("quit", "Exit MyPowerTools").with_separator_before(true),
//!    ])?;
//!
//!    // Atomically update global hotkeys routed into the same callback.
//!    let _sync = tray.sync_hotkeys(&[
//!        HotkeyBinding::new("shell.palette", "Alt+Space", "global", "Open palette")
//!            .with_action("palette"),
//!    ])?;
//!
//!    // Dropping `tray` posts WM_CANCELMODE + WM_CLOSE non-blockingly and never joins the UI thread.
//!    // For graceful process exit, call `tray.shutdown_and_wait(Duration::from_secs(2))`.
//!    # Ok::<(), anyhow::Error>(())
//!    ```
//!
//! 2. **Single-instance & protocol activation (`ShellActivation` wire parity)**
//!    - Acquire [`ShellInstanceLock::acquire(None)`] (default mutex `Local\MyPowerTools.Shell`).
//!    - If already owned by another instance, call [`try_fast_activate_running_shell`] (or
//!      [`try_forward_activation`]) which transfers foreground permission via
//!      `AllowSetForegroundWindow` and writes a 4-byte LE length-prefixed PascalCase JSON frame
//!      to `\\.\pipe\MyPowerTools.ShellActivation`, expecting `0x06` (`ACTIVATION_ACKNOWLEDGED`).
//!    - In the primary instance, start [`ShellActivationServer::start`]. It sends `0x06` before
//!      invoking the callback so slow UI presentation never triggers a duplicate Shell launch.
//!
//! 3. **Cross-elevation named pipes**
//!    - [`ipc::build_cross_elevation_dacl_sddl`] and [`ipc::create_cross_elevation_pipe_server`]
//!      apply the protected DACL (`current user FA`, `BA FA`, `WD 0x12019f`) and stamp the Low
//!      mandatory integrity label (`S:(ML;;NW;;;LW)`) on the **first** pipe instance only so
//!      non-elevated and elevated processes communicate without `SeSecurityPrivilege`.
//!
//! 4. **Autostart, protocol handler, clipboard, and shortcut synthesis**
//!    - [`autostart`]: `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` registration with
//!      `CommandLineToArgvW` quoting.
//!    - [`protocol`]: `HKCU\Software\Classes\mypowertools` URL handler registration.
//!    - [`clipboard`]: `CF_UNICODETEXT` read/write with retry backoff.
//!    - [`shortcut`]: `SendInput` foreground shortcut injection matching `WindowsKeyboardShortcutService`.
//!    - [`foreground`]: `AllowSetForegroundWindow` and named-pipe peer PID lookup.
//!
//! 5. **Non-Windows portability**
//!    - All `windows-sys` imports and Win32 calls are gated with `#[cfg(windows)]`. Pure logic
//!      (menu compilation, ICO parsing, procedural icon rendering, hotkey parsing/reconciliation,
//!      activation framing/URI codec, command quoting, SDDL policy builders) compiles and passes
//!      unit tests on every target; OS-only operations return [`PlatformError::Unsupported`].

pub mod activation;
pub mod autostart;
pub mod clipboard;
pub mod error;
pub mod foreground;
pub mod hotkey;
pub mod icon;
pub mod ipc;
pub mod menu;
pub mod process;
pub mod protocol;
pub mod shortcut;
pub mod tray;
pub mod wide;

pub use activation::{
    ACTIVATION_ACKNOWLEDGED, FAST_ACK_TIMEOUT, FAST_CONNECT_TIMEOUT, MAX_ACTIVATION_FRAME_LEN,
    MAX_ACTIVATION_URI_LEN, MAX_IDENTIFIER_LEN, MAX_TOOL_PAYLOAD_LEN, PRODUCT_ACTIVATION_HOST,
    PRODUCT_SCHEME, SHELL_ACTIVATION_PIPE_NAME, SHELL_MUTEX_NAME, SURFACE_ACTIVATION_ARG,
    ShellActivationRequest, ShellActivationServer, ShellInstanceLock, ToolActivationRequest,
    can_use_fast_activation, create_product_activation_uri, decode_activation_length,
    decode_activation_payload, deserialize_tool_activation, encode_activation_frame,
    normalize_activation_args, parse_product_activation_uri, parse_tool_activation_args,
    read_activation_frame, serialize_tool_activation, try_fast_activate_running_shell,
    try_forward_activation, write_activation_frame,
};
pub use autostart::{
    AutostartState, AutostartStatus, RUN_KEY_PATH, build_autostart_command, disable_autostart,
    enable_autostart, get_autostart, quote_windows_command_arg, validate_autostart_command,
    validate_autostart_id,
};
pub use clipboard::{
    decode_clipboard_utf16_bytes, encode_clipboard_utf16_bytes, read_text as read_clipboard_text,
    write_text as write_clipboard_text,
};
pub use error::PlatformError;
pub use foreground::allow_set_foreground_window;
pub use hotkey::{
    GlobalHotkeyService, HotkeyBinding, HotkeyGesture, HotkeyInvocation, HotkeySyncResult,
    HotkeySyncState, HotkeyTable, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    validate_hotkey_id,
};
pub use icon::{
    IcoEntry, TrayIcon, parse_ico_entries, render_product_icon_rgba, select_best_ico_entry,
    validate_rgba,
};
pub use ipc::{
    LOW_INTEGRITY_LABEL_SDDL, PIPE_PREFIX, PIPE_WORLD_READ_WRITE_MASK,
    build_cross_elevation_dacl_sddl, current_user_sid, format_pipe_path,
    validate_additional_instance_options, validate_sid_string,
};
pub use menu::{CompiledMenu, FIRST_MENU_COMMAND_ID, TrayMenuItem, default_tray_menu};
pub use process::process_private_bytes;
pub use protocol::{
    ProtocolRegistration, RegistryStringEntry, build_protocol_registry_entries,
    read_registered_protocol_command, register_protocol, unregister_protocol,
    validate_protocol_scheme,
};
pub use shortcut::{KeyEventSpec, build_shortcut_events, is_extended_key, send_shortcut};
pub use tray::{
    MAX_NOTIFICATION_BODY_UTF16_LEN, MAX_NOTIFICATION_TITLE_UTF16_LEN, MAX_TOOLTIP_UTF16_LEN,
    Tray, TrayOptions, normalize_tooltip,
};

/// Starts the Windows system tray icon with the product icon and default menu
/// (`"show"`, `"palette"`, `"controls"`, `"quit"`).
///
/// The returned [`Tray`] owns its background message loop and action-dispatch thread. Dropping it
/// initiates non-blocking shutdown so the Core thread is never stalled.
pub fn start_tray(
    on_action: impl Fn(String) + Send + Sync + 'static,
) -> anyhow::Result<Tray> {
    Tray::start(TrayOptions::default(), on_action)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn public_handles_are_send_and_sync() {
        assert_send_sync::<Tray>();
        assert_send_sync::<GlobalHotkeyService>();
        assert_send_sync::<ShellActivationServer>();
        assert_send_sync::<ShellInstanceLock>();
    }

    #[test]
    fn process_private_bytes_signature_is_reexported() {
        let func: fn(u32) -> Option<u64> = process_private_bytes;
        assert_eq!(func(0), None);
    }
}
