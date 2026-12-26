# macOS 13+ Rust Packaging, Validation, Profiling, and Idle CI Commands

## 1. Feed Naming Separation (macOS 12 Safety)

| Target | Channel Feed | Signature | Archive | Manifest | Installer Archive |
|---|---|---|---|---|---|
| Legacy Windows x64 Full | `channel-<ch>.json` | `.sig` | `MyPowerTools-win-x64.zip` | `MyPowerTools-win-x64.manifest.json` | n/a |
| Legacy Windows x64 Web | `channel-<ch>-web.json` | `.sig` | `MyPowerTools-core-win-x64.zip` | `MyPowerTools-core-win-x64.manifest.json` | n/a |
| Legacy macOS 12 (.NET) arm64 | `channel-<ch>-osx-arm64.json` | `.sig` | `MyPowerTools-osx-arm64.zip` | `MyPowerTools-osx-arm64.manifest.json` | `MyPowerTools-Installer-macos-arm64.zip` |
| Legacy macOS 12 (.NET) x64 | `channel-<ch>-osx-x64.json` | `.sig` | `MyPowerTools-osx-x64.zip` | `MyPowerTools-osx-x64.manifest.json` | `MyPowerTools-Installer-macos-x64.zip` |
| **Rust macOS 13+ arm64** | `channel-<ch>-macos13-arm64.json` | `.sig` | `MyPowerTools-macos13-arm64.zip` | `MyPowerTools-macos13-arm64.manifest.json` | `MyPowerTools-Installer-macos13-arm64.zip` |
| **Rust macOS 13+ x64** | `channel-<ch>-macos13-x64.json` | `.sig` | `MyPowerTools-macos13-x64.zip` | `MyPowerTools-macos13-x64.manifest.json` | `MyPowerTools-Installer-macos13-x64.zip` |

`deltas` MUST remain `[]` for all macOS feeds because `.app` bundles are signed as a unit. Existing macOS 12 `osx-*` feeds and workflows are left untouched.

## 2. Explicit `mpt-updater` CLI Contract (`desktop/apps/updater/src/cli.rs`)

`mpt-installer-mac` invokes `mpt-updater` with zero shell interpolation and explicit flags that match `desktop/apps/updater/src/cli.rs`:

```text
mpt-updater <check|apply|status> \
  --channel <stable|nightly|local> \
  --rid <macos13-arm64|macos13-x64> \
  --app-bundle <path/to/MyPowerTools.app> \
  --data-root <path/to/data-root> \
  --json \
  [--feed-url <url-or-local-path>] \
  [--yes] \
  [--force] \
  [--allow-unsigned] \
  [--no-open-app] \
  [--exclude-pid <pid>]...
```

- Progress events are emitted unconditionally on stderr: `{"event":"download-progress","file":"...","received":N,"total":M,"percent":P}` or `[stage] message`.
- Final JSON object on stdout matches `LastCheckReport`, `LastUpdateReport`, or `OtaStatus`.
- Note: `mpt-updater` does not yet expose a `feed-create` subcommand. `release-ota.sh --signing-key-path <key>` uses `feed-create` if present in the supplied `mpt-updater`, otherwise signs OpenSSL Ed25519 PEM keys via `openssl pkeyutl -sign -rawin`, and refuses to silently fall back to unsigned output.

## 3. Build, Bundle, Smoke Test, and Validation CI Commands (macOS 13+)

```bash
# 1. Cross-compile / build all 8 Rust binaries for arm64 and x64 (including required mpt-capture)
cargo build --release --target aarch64-apple-darwin
cargo build --release --target aarch64-apple-darwin -p mpt-screenshot --features capture-bin --bin mpt-capture

cargo build --release --target x86_64-apple-darwin
cargo build --release --target x86_64-apple-darwin -p mpt-screenshot --features capture-bin --bin mpt-capture

# 2. Run installer unit, contract & CPUI offscreen tests + cross-platform packaging tests
cargo test --offline --manifest-path desktop/apps/installer-mac/Cargo.toml
python3 -m unittest desktop/packaging/macos/tests/test_packaging.py

# 3. Assemble MyPowerTools.app and MyPowerTools Installer.app (no signing by default)
desktop/packaging/macos/build-bundle.sh --arch arm64 --profile release
desktop/packaging/macos/build-bundle.sh --arch x64 --profile release
desktop/packaging/macos/build-installer-bundle.sh --arch arm64 --profile release
desktop/packaging/macos/build-installer-bundle.sh --arch x64 --profile release

# 4. Validate bundle structure, mpt-capture, colocated siblings, PkgInfo, helper identities,
#    LSUIElement, zero legacy .NET, zero escaping symlinks, Mach-O arch, and linkage (without running)
desktop/packaging/macos/validate-bundle.sh \
  --app artifacts/publish/macos13-arm64/MyPowerTools.app \
  --arch arm64 --check-linkage --json
desktop/packaging/macos/validate-bundle.sh \
  --installer artifacts/publish/macos13-arm64/MyPowerTools\ Installer.app \
  --arch arm64 --json

# 5. Non-destructive staging smoke test (never runs the app, never signs, never calls launchctl)
desktop/packaging/macos/smoke-test.sh \
  --app artifacts/publish/macos13-arm64/MyPowerTools.app \
  --installer artifacts/publish/macos13-arm64/MyPowerTools\ Installer.app \
  --arch arm64

# 6. Inspect signing & notarization plan without signing or contacting Apple
desktop/packaging/macos/sign-and-notarize.sh \
  --bundle artifacts/publish/macos13-arm64/MyPowerTools.app \
  --identity "Developer ID Application: <Team>" --notarize --dry-run

# 7. Build signed/verified macOS 13+ OTA assets locally (no upload/deploy)
desktop/packaging/macos/release-ota.sh \
  --arch arm64 \
  --app artifacts/publish/macos13-arm64/MyPowerTools.app \
  --channel local \
  --allow-unsigned

# 8. Opt-in LaunchAgent lifecycle & dry-run transactional install/uninstall
desktop/packaging/macos/manage-launch-agent.sh status --json
desktop/packaging/macos/manage-launch-agent.sh enable --dry-run
desktop/packaging/macos/install-macos.sh \
  --source-app artifacts/publish/macos13-arm64/MyPowerTools.app --dry-run
desktop/packaging/macos/install-macos.sh \
  --source-app artifacts/publish/macos13-arm64/MyPowerTools.app --enable-launch-agent --dry-run
desktop/packaging/macos/uninstall-macos.sh --dry-run
```

For real CI signing (when secrets are explicitly configured on macOS runners):
- Pass `--sign-identity "$MACOS_SIGN_IDENTITY"` (and `MPT_NOTARY_APPLE_ID`, `MPT_NOTARY_TEAM_ID`, `MPT_NOTARY_PASSWORD` env vars for `--notarize`), then rerun `validate-bundle.sh --verify-signature --check-linkage`.

## 4. Profiling and Idle Acceptance CI Commands (Real macOS 13+ Hardware)

```bash
# Snapshot physical memory footprint without launching clients
python3 desktop/packaging/macos/measure-idle-rust.py \
  --app /Applications/MyPowerTools.app --snapshot \
  --output /tmp/mpt-rust-snapshot.json

# Standard idle CPU & memory gate (60s warm-up, 120s observation, <= 1% single core)
python3 desktop/packaging/macos/measure-idle-rust.py \
  --app /Applications/MyPowerTools.app \
  --footprint \
  --output /tmp/mpt-rust-idle.json

# Headless core-only comparison after closing GUI window
python3 desktop/packaging/macos/measure-idle-rust.py \
  --app /Applications/MyPowerTools.app \
  --shell-closed --footprint \
  --output /tmp/mpt-rust-idle-core-only.json

# Native call-stack and memory diagnostics (run separately from idle CPU gate)
sample MyPowerTools 10 -file /tmp/MyPowerTools.sample.txt
sample mpt-core 10 -file /tmp/mpt-core.sample.txt
vmmap -summary "$(pgrep -x MyPowerTools)" > /tmp/MyPowerTools.vmmap.txt
vmmap -summary "$(pgrep -x mpt-core)" > /tmp/mpt-core.vmmap.txt

# Instruments traces (requires full Xcode)
xcrun xctrace record --template 'Time Profiler' --attach mpt-core --time-limit 30s --output /tmp/mpt-core-cpu.trace
xcrun xctrace record --template 'System Trace' --attach mpt-core --time-limit 30s --output /tmp/mpt-core-wakeups.trace
```

## 5. Preserved Identities, Binary Layout & Rollback Notes

- Outer app: `com.mypowertools.desktop`, executable `MyPowerTools`, `LSUIElement=true`, URL scheme `mypowertools://`, `PkgInfo=APPL????`.
- Colocated executables directly under `Contents/MacOS/` (required by `desktop/apps/desktop/src/external.rs::sibling`, `desktop/apps/core/src/runtime.rs::launch`, and `mpt-screenshot::locate_capture_binary`):
  - `MyPowerTools`, `mpt-core`, `mpt-web`, `mpt-updater`, `mpt-capture` (keeps TCC Screen Recording/Accessibility bound to `MyPowerTools.app`).
- CLI executables under `Contents/MacOS/Cli/`:
  - `mpt`, `mpt-updater`, `mpt-transfer-mcp`.
- Installer app: `com.mypowertools.installer`, executable `mpt-installer-mac`, bundles `mpt-updater`.
- Helper identities under `Contents/MacOS/Helpers/` (no `CFBundleURLTypes`):
  - `MyPowerTools Runner.app` -> `com.mypowertools.runner`, executable `mpt-core`, `LSUIElement=true`
  - `MyPowerTools Web.app` -> `com.mypowertools.web`, executable `mpt-web`, `LSUIElement=true`
  - Optional preserved templates: `MyPowerTools Shell.app` (`com.mypowertools.shell`), `MyPowerTools ServiceManager.app` (`com.mypowertools.servicemanager`, `LSBackgroundOnly=true`), `MyPowerTools Remote Notifications.app` (`com.mypowertools.remote-notifications`)
- Opt-in LaunchAgent lifecycle:
  - Fresh installs do NOT install `com.mypowertools.runner` unless `--enable-launch-agent` or `manage-launch-agent.sh enable` is run.
  - `com.mypowertools.runner` runs `Contents/MacOS/mpt-core --data-root <data_root>` (plus optional `--headless`). Legacy `--modules` and `--deploy-root` flags are removed.
  - Upgrades preserve an existing opted-in `com.mypowertools.runner` agent (and restore previous plist bytes verbatim on rollback). Legacy `com.mypowertools.servicemanager` is booted out, backed up, and removed when `ServiceUnits/runner-hosted` is present, and restored verbatim on rollback.
- User data (`~/Library/Application Support/MyPowerTools`) stays outside `.app` and is preserved across upgrades and default uninstall.
- Failed swaps restore the timestamped backup bundle (`MyPowerTools.backup.<ts>.<id>.app`), saved plists, and previous `installed-release.json`; double failures preserve staging and write `ota-state/ROLLBACK-FAILED.txt`.
