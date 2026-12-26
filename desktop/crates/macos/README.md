# `mpt-macos`

Pure Rust macOS 13+ platform layer for MyPowerTools desktop and Core runtimes, ported from
`src/MyPowerTools.Platform.Mac` and `native/macos/MptMacNative` onto `objc2` frameworks
(`AppKit`, `Foundation`, `UserNotifications`) plus minimal C-ABI bindings to `Carbon`,
`ApplicationServices`, `CoreFoundation`, and Darwin `libproc`. No legacy .NET or Objective-C++
helper library is required.

## Startup, Shutdown, and UI Handoff

1. **Main thread owns AppKit**: Call `mpt_macos::run_tray`, `run_tray_with_options`,
   `run_tray_with_background_core`, or (with `--features tokio-runtime`) `run_tray_with_tokio`
   on the **process main thread**. AppKit initializes `NSApplication` with
   `NSApplicationActivationPolicy::Accessory`.
2. **Background Core / Tokio runtime**: Spawn Core IPC, watchers, and quota polling on a
   background thread. Use the cloned `TrayHandle` to push quota updates (`update_quota`) or
   trigger exit (`request_quit`) — updates are always marshaled onto the main queue.
3. **Events delivered to `Fn(String) + Send + Sync + 'static`**:
   - `"show"` — show/focus the UI window (also emitted on Dock/Finder reopen via
     `NSApplicationDelegate::applicationShouldHandleReopen:hasVisibleWindows:`). Legacy
     `"open-shell"` normalizes to `"show"`.
   - `"palette"` — open the command palette. Legacy `"command-palette"` normalizes to `"palette"`.
   - `"quit"` — stop background services and terminate. Legacy `"exit-application"` normalizes
     to `"quit"`. When `TrayOptions::stop_on_quit_event` is `true` (default), the tray posts a
     wake event after `[NSApp stop:nil]` so `NSRunLoop` exits cleanly.
   - `"close-shell-only"` — emitted only after the user confirms closing the UI process in the
     memory submenu modal `NSAlert` (verifying bundle identifier `com.mypowertools.shell`).
4. **Window close vs hide**: `WindowLifecycleState` defaults to `CloseBehavior::HideWindow`
   (preserving pages, bindings, and drafts). Opt-in `CloseBehavior::ExitUiProcess` closes only
   the UI process while the menu bar item, global hotkeys, and background services keep running.
5. **Detached launchd exit**: When the tray runs inside a `launchd` agent, call
   `request_detached_exit(application_root)` so Launch Services spawns the exit handler outside
   the agent job instead of calling `launchctl bootout` on itself mid-cleanup.

## Feature Flags & Platform Guards

- **Minimum OS**: macOS 13.0 (`MINIMUM_MACOS_VERSION = (13, 0, 0)`), enforced by
  `ensure_macos_13()` on tray startup.
- **Cross-platform builds**: All macOS frameworks are gated behind `#[cfg(target_os = "macos")]`
  and `[target.'cfg(target_os = "macos")'.dependencies]`. On Windows and Linux, every runtime
  entrypoint compiles cleanly and returns `MacError::UnsupportedPlatform` / `"unsupported"`.
- **Optional feature**: `tokio-runtime` enables `run_tray_with_tokio`.

## Modules

- `tray` — `NSStatusItem`, menu, quota ring bitmap renderer, `mac-memory` submenu, `run_tray`
- `lifecycle` — close/hide/reopen/terminate state machine, AppKit delegates, hide observer
- `notification` — `UNUserNotificationCenter` auth probe, delegate, delivery, activation URI
  handling, opt-in dev-only `osascript` fallback
- `clipboard` — `NSPasteboard` PNG read (with TIFF->PNG fallback) and UTF-8 text read/write
- `keycodes` — shared gesture parser + ANSI macOS key codes + Carbon / `CGEventFlags` masks
- `accessibility` — non-prompting `AXIsProcessTrusted` probe + explicit prompt helper
- `hotkey` — Carbon `RegisterEventHotKey` background event queue thread + pure `HotkeyRegistry`
- `shortcut` — CoreGraphics `CGEvent` shortcut synthesis with reverse modifier release
- `launchd` — plist XML escaping, atomic writes, `LaunchdAutostart`, `LaunchdServiceManager`,
  and `MacHostStartup` launchctl ownership matching
- `memory` — `libproc` process-group footprint accounting + `WindowMemoryController` state machine
- `quota` — Codex app-server / session JSONL tail parser + tooltip / countdown formatter
- `adb` — `adb devices -l` parser and macOS install path resolver
- `capabilities` — `PlatformId`, macOS 13 check, and 17-entry capability registry
- `error` — typed `MacError`, `OperationResult`, `ServiceStatus`

## Testing

All tests are deterministic, side-effect free, and use temporary fixtures or injected fakes
(never touching real `~/Library/LaunchAgents`, `~/.codex`, Accessibility prompts, hotkeys, or
system settings):

```sh
cargo test --offline --manifest-path desktop/crates/macos/Cargo.toml
```
