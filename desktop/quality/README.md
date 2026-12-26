# `mpt-quality` — Rust Desktop Quality Gate

Zero-dependency, Edition 2024 Rust crate providing read-only, least-privilege quality gates for the MyPowerTools Windows and macOS desktop rewrite (`desktop/`).

## Official Binaries Tracked

- `MyPowerTools` (UI shell)
- `mpt-core` (background core runtime & embedded service management)
- `mpt` (CLI)
- `mpt-transfer-mcp` (transfer MCP server)
- `mpt-web` (web surface host)
- `mpt-broker` (privileged broker, Windows-only)
- `mpt-remap` (input remap host, Windows-only)
- `mpt-capture` (capture helper, tracked in `OFFICIAL_BINARIES` and allowlisted as an optional Rust sidecar until packaging scripts ship it)
- `mpt-updater` (updater)

Platform-specific release layout inventories enforced by `audit-release`:

- `windows-flat` (matches `desktop/packaging/windows/layout-spec.json`): 8 flat-root `.exe` binaries plus allowlisted `mpt-capture.exe` (and any `--allow-rust-sidecar`).
- `macos-app` (matches `desktop/packaging/macos/build-bundle.sh`): 6 bundle binaries (`Contents/MacOS/MyPowerTools`, `Contents/MacOS/Cli/{mpt,mpt-updater,mpt-transfer-mcp}`, `Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core`, `Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web`), optional preserved helper bundles, required `modules`/`ServiceUnits` directories, XML `Info.plist` checks, plus allowlisted `Contents/MacOS/Cli/mpt-capture`.
- `macos-installer` (matches `desktop/packaging/macos/build-installer-bundle.sh`): `Contents/MacOS/mpt-installer-mac` and `Contents/MacOS/mpt-updater`.

## Default Release Budgets

| Metric | Limit | Notes |
|---|---|---|
| Background private memory | **100 MiB** | `mpt-core`, `mpt`, `mpt-transfer-mcp`, `mpt-broker`, `mpt-remap`, `mpt-updater` |
| Shell private memory | **60 MiB** | `MyPowerTools` |
| Combined desktop private memory | **160 MiB** | `shell + background` (`webview` and `third_party` reported separately) |
| Combined CPU (1-core basis) | **1.0%** | `user + kernel` (+ reaped children where OS supports it) |
| Shell CPU (1-core basis) | **0.1%** | `MyPowerTools` only |
| macOS minimum observation | **120 s** | Default warm-up 60 s, sample spacing 5 s (per `docs/MACOS_POWER_ACCEPTANCE.md`) |

Private commit (`PrivateUsage` on Windows / `physical_footprint` on macOS) and resident memory (`WorkingSetSize` / `resident_size`) are always measured, reported, and diffed separately. Pass `--enforce-resident` to hard-fail on resident overruns too.

## Subcommands

- `snapshot` — One-off read-only process-tree snapshot (no launching, no IPC, no elevation).
- `measure` — Timed scenario evaluation (`idle-baseline`, `shell-visible`, `shell-hidden`, `shell-closed`, `webview-active`, `custom`).
- `compare` — A/B comparison harness (baseline vs candidate JSON, outputs JSON and Markdown).
- `audit-release` — Validates platform-specific release layouts (`--layout auto|windows-flat|macos-app|macos-installer|generic`), required binaries, allowlisted Rust sidecars (`mpt-capture`, `--allow-rust-sidecar`), PE32/PE32+ CLR headers, Windows GUI subsystem, Mach-O/ELF headers, XML `Info.plist` identities (`--expected-version`), forbidden .NET/legacy/debug artifacts, symlink confinement, and SHA-256 manifests.
- `nav-hook` — Analyzes 100-navigation checkpoint streams with OLS regression slope & churn checks.
- `soak-hook` — Initializes a 24-hour soak plan (`init`), appends single-shot checkpoints (`checkpoint`), or analyzes drift/gaps/handles/CPU (`analyze`).
- `gate` — Evaluates combined quality gates (`ci-offline`, `windows-release`, `macos-release`, `full-release`); rejects fixture evidence in release profiles.
- `check-workspace` — Offline hygiene checks on `desktop/`, quality scripts, and `.github/workflows/rust-desktop.yml`.

## Least Privilege & Snapshot Error Acceptance

- Uses `PROCESS_QUERY_LIMITED_INFORMATION` only on Windows and `ps` + `proc_pid_rusage` (`RUSAGE_INFO_V1`) on macOS.
- Never elevates, deploys, terminates processes, registers background tasks/daemons, reads user home data directories, or launches installed apps.
- Snapshot errors fail closed by default. Eligible errors (`access_denied`, `permission_restricted`, `reaped_child_unavailable`) may be explicitly waived with both `--accept-snapshot-error <KIND>` and `--accept-snapshot-error-reason <TEXT>`, keeping `evidence_complete: false`. Non-waivable errors (`pid_reused`, `reaped_child_counter_decreased`, `parse_failed`, `platform_unsupported`, or missing core binary readings) always fail release mode.

## Offline Verification

```bash
cargo test --offline --manifest-path desktop/quality/Cargo.toml
```

Helper scripts live in `desktop/quality/scripts/` (`run-quality-gate.{ps1,sh}`, `ab-harness.{ps1,sh}`, `soak-and-nav-hooks.{ps1,sh}`). All Windows scripts run subprocesses with `CreateNoWindow = $true` and never deploy, kill, persist, or launch installed apps.

GitHub Actions workflow `.github/workflows/rust-desktop.yml` triggers only on `pull_request` and `workflow_dispatch`, uses `permissions: contents: read`, and contains zero secrets or deployment steps.
