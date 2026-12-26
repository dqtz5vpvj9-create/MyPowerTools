# Remote Notifications (`mpt-remote-notifications`) Integration Guide

Rust rewrite of MyPowerTools Remote Notifications (`desktop/tools/remote-notifications`),
compatible with the legacy .NET desktop service/store (`RemoteNotifications.Service`,
`RemoteNotificationsLegacyStore`, `RemoteNotificationHttpPoller`) and the Android MPT
adapter (`RemoteNotifications.Android`).

## Feature flags

- `default = ["backend"]` — exports `execute`, `run`, `subscribe_events`, `model`,
  `markdown`, `settings`, `store`, `poller`, `notifications`, and `service`.
- `ui` — exports `ui::Page` (native `cpui = "=0.4.3"` surface, zero network I/O on paint).
- Build UI-only with `--no-default-features --features ui`.

## Public Rust interface

| Symbol | Purpose |
| --- | --- |
| `execute(root: &Path, command: &str, args: Value) -> Result<Value>` | Host command router for all legacy and new opt-in commands. |
| `run(root: PathBuf, unit: String, cancel: CancellationToken) -> Result<()>` | Supervised background worker for unit `remote-notifications.service`. Holds exclusive `<data_root>/remote-notifications.service.lock`. |
| `service::run_with_options(root, unit, cancel, ServiceOptions)` | Test/embed entry point with injectable `NotificationSink` and `ControlEndpoint::Disabled`. |
| `subscribe_events(root: &Path) -> NotificationEventSubscription` | Push-based async `tokio::sync::broadcast` subscription (capacity 256) for `message.received`, `backfill.completed`, `inbox.cleared`, `server.connected`, and `server.disconnected`. Zero polling; never carries private key paths, key bytes, or `sig=` tokens. |
| `notifications::ActivationRegistrationPlan::for_executable(exe, start_menu_dir)` | Pure plan builder for Windows AUMID, `HKCU\Software\Classes\mypowertools`, and Start Menu `.lnk` metadata (no side effects). |
| `notifications::register_windows_activation_opt_in(&plan)` | Opt-in Windows registration (AUMID + HKCU protocol + Start Menu `.lnk` via typed `IShellLinkW` / `IPersistFile` / `IPropertyStore`). Never called automatically or during tests. |
| `settings::parse_legacy_settings_json(raw)` | Pure validator for legacy settings aliases; rejects raw PEM key material in `privateKeyPath`. |
| `settings::import_legacy_settings_file(source, target, overwrite)` | Opt-in file import without reading private key contents. |
| `settings::read_windows_legacy_registry_opt_in()` | Opt-in read-only reader for `HKCU\Software\AndroidTools\Page1` (Windows only; returns `Ok(None)` elsewhere). |
| `store::HistoryStore::import_legacy_registry_snapshot(snapshot, overwrite_settings)` | Pure cross-platform migration of legacy registry values (skips `test-inject-*`, caps `recent_hashes` tail 200, maps `__all__` → `None`). |
| `model::BannerPreview::from_record(record, message_id, persistent)` | Pure banner title/body/quote/suppression preview matching `RemoteNotificationAndroidBanner` and `RemoteNotificationWindowsToastPublisher`. |
| `model::format_display_message(message)` | Strips redundant `[label]` prefix and re-attaches leading/trailing quote blocks as a single `For reference:` appendix. |
| `model::truncate_utf16_units(value, max_units)` | UTF-16 code-unit safe truncation for WinRT `Tag` (16) and `Group` (64). |

## Host wiring notes

1. **Background worker ownership**: start `run(data_root, "remote-notifications.service", cancel)`
   exactly once per data root. A second concurrent owner is rejected cleanly via
   `remote-notifications.service.lock`, and cancellation releases the lock and shuts down
   control listeners via RAII drop guards.
2. **Real-time host events**: call `subscribe_events(&data_root)` and await
   `recv_until(&cancel)`. Handle `NotificationEventItem::Lagged(n)` by refreshing state
   via `execute(&data_root, "remote-notifications.state", json!({}))`. Do not poll
   `remote-notifications.events.poll` in a tight loop when push subscription is available.
3. **Windows toast activation (opt-in)**: `WindowsToastSink::new()` does **not** mutate
   HKCU or Start Menu shortcuts automatically. Call `register_windows_activation_opt_in(&plan)`
   explicitly from installer/upgrade or explicit user setup (or construct
   `WindowsToastSink::new().with_auto_register(true)` in a standalone Windows worker).
   When handling click activation, pass the raw argv or URI into
   `model::parse_launch_uri_arg` / `execute(..., "remote-notifications.activate", ...)` —
   both direct `mypowertools://remote-notification?id=...` and host-wrapped
   `mypowertools://activate?payload=...` (scoped to `toolId == "remote-notifications"`) are supported.
4. **Legacy migration (opt-in)**: invoke `remote-notifications.settings.import-legacy` with
   an explicit `sourcePath`, `registrySnapshot`, or `fromWindowsRegistry: true`. Omitting all
   three returns an error by design.
5. **macOS low-power behavior**: `next_poll_delay` applies exponential backoff (capped at 60 s)
   only after repeated offline failures on macOS, heartbeat file writes are suppressed on macOS,
   and read/status/UI-paint commands never initiate network I/O or background polling.
6. **Testing safety**: set `MPT_REMOTE_NOTIFICATIONS_ALLOW_TEST_BACKEND=1` plus
   `MPT_REMOTE_NOTIFICATIONS_NOTIFICATION_MODE=disabled|record` (and record path), or inject
   `RecordingSink` through `ServiceOptions`. Unit tests use loopback TCP sockets, temporary
   directories, and pure DTO snapshots only — never live sends, real registry access, or
   Start Menu writes.

## Preserved & added commands

Existing commands remain unchanged:
`ping`, `state`/`get_state`/`remote-notifications.state`,
`android-tools.notifications.open-inbox`, `android-tools.notifications.server.check`,
`android-tools.notifications.sync-now`/`poll`, `android-tools.notifications.inbox.summary`,
`android-tools.notifications.test-event`/`inject`, `remote-notifications.settings.get`,
`remote-notifications.settings.save`, `remote-notifications.settings.reset`,
`remote-notifications.settings.test`, `remote-notifications.filter.set`,
`remote-notifications.banner.set`, `remote-notifications.clear-prompt`,
`remote-notifications.messages.clear`, `remote-notifications.messages.ack`,
`remote-notifications.messages.mark-visible-read`, `remote-notifications.message.detail`,
`remote-notifications.message.copy-text`, `remote-notifications.activate`,
`remote-notifications.status`, `remote-notifications.subscription.status`,
`remote-notifications.commands.list`, `remote-notifications.events.poll`,
`remote-notifications.notifications.probe`.

Added opt-in / pure commands:
- `remote-notifications.banner.preview` (pure preview, `published: false`)
- `remote-notifications.settings.import-legacy` (explicit opt-in source required)
- `remote-notifications.activation.register` (defaults to `dryRun: true`; executes only when `confirm: true && dryRun: false`)

## Known gaps

- **Android NotifyApp parity scope**: verified against the 7 readable Kotlin reference files in `phone-reference/com/androidtools/notify/` (`DedupDatabase.kt`, `DeviceRegistration.kt`, `NotificationHistoryJson.kt`, `NotificationRepository.kt`, `NotificationServerSync.kt`, `NotifyFirebaseService.kt`, `UnifiedPushReceiver.kt`). Fixed numeric/null timestamp deserialization, Unix epoch parsing, Claude `claude-event:` semantic dedup for fresh-transport-ID retries, and sorted Stop-duplicate / equal-timestamp completion merging. Push-transport-only behaviors (FCM/UnifiedPush receivers, `DeviceRegistration` token registration, and `trustAll` TLS bypass) are intentionally not ported to desktop.
- **macOS `UserNotifications` sink wired (`mpt-macos`)**: `Cargo.toml` wires `mpt-macos = { path = "../../crates/macos", optional = true }` under `[target.'cfg(target_os = "macos")'.dependencies]` enabled by feature `backend`. `notifications::macos_notification::MacOsNotificationSink` queries `authorization_status()` (installing the click delegate with zero approval prompt), keeps `prompt_on_publish = false` by default so service startup and background delivery never trigger a manual approval prompt, suppresses silent categories before calling the provider, and respects `MPT_ALLOW_UNIDENTIFIED_NOTIFICATION_FALLBACK=1` for dev-only `osascript` fallback.
- **Build/test execution**: sandbox shell execution fails in this worktree environment; parent build lane should run `rustfmt --check`, `cargo test --offline --manifest-path desktop/tools/remote-notifications/Cargo.toml`, `cargo check --offline --no-default-features --features ui --manifest-path desktop/tools/remote-notifications/Cargo.toml`, and macOS/Windows target compilation checks (including verifying `mpt-macos` linkage on macOS).
