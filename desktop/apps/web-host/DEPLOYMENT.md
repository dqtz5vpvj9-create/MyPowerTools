# `mpt-web` Deployment & Runtime Requirements

`mpt-web` replaces `MyPowerTools.WebToolHost` and desktop `CloudAuthorization` with a standalone, zero-.NET Rust library and helper binary.

## Build & Features

- **Edition**: Rust 2024 (`rust-version = 1.85+`).
- **Default feature (`native-webview`)**:
  - **Windows**: compiles `src/platform/windows_webview2.rs` using `webview2-com` + `windows` (with `WebView2LoaderStatic.lib` on MSVC) and embeds `assets/mpt-web.manifest` (`PerMonitorV2`, `asInvoker`, `longPathAware`).
  - **macOS**: `build.rs` compiles `src/platform/macos_wkwebview.m` via `xcrun clang -fobjc-arc -mmacosx-version-min=12.0` and links `Cocoa`, `WebKit`, and `Foundation`.
  - **Other platforms**: native embedded web views return `unavailable`; policy, cloud callback validation, quick-panel fallback, and lifecycle management remain usable.
- **Headless/core tests (`--no-default-features`)**: disables WebView2/WKWebView compilation so core protocol, origin validation, redaction, cloud callback, quick-panel fallback, lifecycle, and 60-second idle suspend tests run without platform web SDKs.

## Runtime Prerequisites

### Windows
- **OS**: Windows 10/11 (x64/ARM64).
- **Microsoft Edge WebView2 Evergreen Runtime** must be installed on the machine. If missing (`ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND`), `mpt-web` emits a `state` event with `"state": "unavailable"` and `"phase": "runtime-missing"` and exits cleanly without crashing the Shell.
- **MSVC CRT / Manifest**: `build.rs` embeds `assets/mpt-web.manifest` for MSVC builds so child HWNDs track mixed-DPI monitors without blurring or clipping misalignment. For GNU targets, embed the manifest manually if shipping a GUI binary.
- **Child-tree & parent-death cleanup**: spawned subprocesses are placed in a Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. When `--parent-pid` exits (cleanly or via crash), `mpt-web` terminates its WebView controller and child tree and exits.
- **External HTTPS**: `--cloud-login baidu` calls `https://api.oplist.org/baiduyun/requests?server_use=true&driver_txt=baiduyun_go` via `WinHTTP` with redirects disabled and a 30-second timeout.
- **Bundle path**: place `mpt-web.exe` under `<install-root>/WebToolHost/mpt-web.exe` (or `<install-root>/mpt-web.exe` matching the parent Rust Shell locator).

### macOS
- **OS**: macOS 12.0 or newer (uses `WKWebView` media capture permission delegate and `NSWindowSharingNone` on cloud login windows).
- **Build tools**: Xcode Command Line Tools (`xcrun clang`, `xcrun ar`).
- **Low-power idle policy**: no polling loops run while hidden. The host wakes on AppKit events, stdin `DISPATCH_SOURCE_TYPE_READ`, parent exit `DISPATCH_SOURCE_TYPE_PROC`, or the single idle-suspend timer at 60 seconds (releasing `WKWebView` and its `WebContent` process when unpinned and with no active operations).
- **App Sandbox / Hardened Runtime / Entitlements** (when signing the `.app` bundle):
  - `com.apple.security.network.client` (required for HTTP/HTTPS web panels and OpenList OAuth request).
  - Camera/microphone entitlements only if your distribution enables opt-in `camera`/`microphone` privileges; by default all WebView permissions are denied.
  - `WKWebsiteDataStore.nonPersistentDataStore` is used for `--cloud-login` so no cookies, localStorage, or caches persist to disk.
- **Bundle path**: place `mpt-web` under `<App>.app/Contents/MacOS/Helpers/mpt-web` and sign it with the app's Developer ID identity.

## CLI Contract

```text
# On-demand web panel
mpt-web --tool <id> --source <url> [--allowed-origin <origin>]... --parent-pid <pid> \
        [--parent-hwnd <hwnd>] [--quick-panel] [--allow-external-fallback] \
        [--allow-privilege <name>]... [--idle-suspend-secs <secs>] [--pinned]

# Protected provider sign-in (isolated ephemeral session, zero privileges)
mpt-web --cloud-login quark|baidu
```

Exit codes:
- `0`: clean shutdown, or cloud login finished (completed JSON or `null` when user closed/cancelled).
- `1`: host initialization or runtime failure.
- `2`: invalid CLI arguments, invalid tool ID, disallowed origin/URI, or disallowed privilege combination.

### Allowed `--allow-privilege` names (all denied by default; forbidden with `--cloud-login`)
`bridge`, `camera`, `microphone`, `geolocation`, `notifications`, `clipboard-read`, `downloads`, `context-menu`, `dev-tools`, `autofill`, `password-autosave`, `script-dialogs`, `external-drop`, `manual-navigation`.

`hostObjects` is permanently disabled and cannot be opted in.

## Wire Protocol

Line-delimited UTF-8 JSON, maximum frame length **16 KiB** (`16384` bytes), `protocolVersion: 1`.

- **Stdin commands**: `bounds`, `reload`, `navigate`, `focus`, `bridge-response`, `set-active`, `set-pinned`, `set-operation-active`, `activity`, `suspend`, `resume`, `open-external`, `shutdown`.
- **Stdout events**:
  - `state` (`loading`, `ready`, `suspended`, `unavailable`, `failed`) — includes `phase`, redacted `message`, `pid`, `protocolVersion: 1`.
    - Note: legacy .NET Shell only handled `loading`/`ready`/`unavailable`/`failed`; the Rust Shell consumes `suspended` (`phase: "idle-suspended"`) to show a lightweight resume state after 60s idle.
  - `shortcut` (`gesture`, `pid`, `protocolVersion: 1`)
  - `focusMove` (`direction`: `"next"` | `"previous"`, `pid`, `protocolVersion: 1`)
  - `bridgeRequest` (`payload`, `pid`, `protocolVersion: 1`) — emitted only when the `bridge` privilege is opted in and the sender URL matches `allowedOrigins`.

### Cloud Login Callback Contract (stdout)
Matches `MyPowerTools.AvaloniaSdk.MptCloudAuthorizationResult` serialized with default `System.Text.Json` PascalCase keys:

```json
{"ProviderId":"quark","CredentialKind":"cookie","Credential":"..."}
{"ProviderId":"baidu","CredentialKind":"refreshToken","Credential":"..."}
```

When the user cancels or closes the login window before completing authorization, stdout receives:

```json
null
```

Credentials are never logged, never placed on command lines or environment variables, hidden from `Debug`/`Display`, and zeroized on `Drop`.

## Security & Privacy Notes

- **Origin policy**: enforces scheme (`http`, `https`, or `file` for explicit tool surfaces), forbids embedded URL userinfo (`user:pass@host`), normalizes default ports, matches `file://` origins strictly at directory boundaries, and blocks disallowed subresources with HTTP `403`.
- **External URL fallback**: permitted **only** for quick panels (`SurfaceKind::QuickPanel` with `openExternal: true`) and strictly restricted to `http`/`https` URLs without userinfo. Regular tool surfaces and cloud login sessions never fall back to the system browser.
- **Idle suspend**: releases the native WebView/controller after **60 seconds** (configurable) when hidden, unpinned, and with zero active operations. Pinned panels and panels with active operations are preserved until unpinned / operations complete, after which a fresh idle window begins.
- **Redaction**: all error messages and emitted state strings pass through `redact_secrets`, masking credential fields, JSON secret properties, cookies (`__puus`, `BDUSS`, `STOKEN`, etc.), OAuth URL fragments/query parameters, and `mpt://pair/...` / `mpt://cloud/...` links.
