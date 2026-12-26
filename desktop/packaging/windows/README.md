# MyPowerTools Windows Packaging (Rust Native)

This directory defines the Rust-native Windows release layout, staging script, and
Inno Setup wrapper for MyPowerTools with **zero .NET dependencies**.

## Required Flat Root Layout

`layout-spec.json` defines the 8 required compiled Rust executables placed directly at
the release root:

- `MyPowerTools.exe`
- `mpt-core.exe`
- `mpt.exe`
- `mpt-broker.exe`
- `mpt-remap.exe`
- `mpt-transfer-mcp.exe`
- `mpt-web.exe`
- `mpt-updater.exe`

Optional root executable (`optionalRootExecutables`):

- `mpt-capture.exe` — staged and verified **only** when present in `-BinaryDir`
  (omitted cleanly when not built; never required).

## Staging a Release

`stage-windows-release.ps1` takes a compiled binary directory and stages the layout
atomically:

```powershell
pwsh -NoLogo -NoProfile -NonInteractive -File desktop/packaging/windows/stage-windows-release.ps1 `
  -BinaryDir target/x86_64-pc-windows-msvc/release `
  -OutputDir artifacts/release/win-x64-rust `
  -Version 1.0.0 `
  -Channel stable `
  -CreateZip `
  -AllowUnsigned
```

The script enforces:

1. All 8 required root executables exist and are ordinary files (no symlinks).
2. Optional `mpt-capture.exe` is staged only when present, and passes the same
   non-symlink and zero-CLR checks.
3. Zero forbidden .NET directories (`Runtime/dotnet`, `shared/Microsoft.*`, `host/fxr`).
4. Zero forbidden .NET files (`hostfxr.dll`, `coreclr.dll`, `clrjit.dll`,
   `*.runtimeconfig.json`, `*.deps.json`, `MyPowerTools.*.dll`).
5. PE header inspection rejecting any `.exe` or `.dll` containing a CLR COM descriptor.
6. No private key material (`*private*`, `*.key`, `*.pem`, `*.pfx`) may be staged.
7. Emits `build-provenance.json` (`schemaVersion: 3`, `runtime: "rust-native"`,
   `dotnetRequired: false`) and deterministic `MyPowerTools-win-x64.manifest.json`.
8. Performs **no** live downloads, **no** installs, and **no** signing. Unsigned
   `channel-<channel>.json` is written only when `-AllowUnsigned` is explicitly passed.

## Rust-Only Windows Dev Layout (Version-Pinned Subdirectories)

`start-windows-dev-rust.ps1` updates a Rust-only Windows development layout **without**
running any installer (`MyPowerTools.iss`, `install-windows.ps1`, `msiexec`, or
`mpt-updater.exe install`) and **without** requiring any `.NET` runtime:

```powershell
pwsh -NoLogo -NoProfile -NonInteractive -File desktop/packaging/windows/start-windows-dev-rust.ps1 `
  -BinaryDir target/x86_64-pc-windows-msvc/debug `
  -Version 0.1.0
```

By default it stages into `%LOCALAPPDATA%\Programs\MyPowerTools\app-<Version>` (or a
validated relative `-AppSubdir`, or flat root with `-Flat`), writes
`dev-update.manifest.json` (`installerExecuted: false`, `runtime: "rust-native"`) and
`active-version.json` (no symlinks/junctions), preserves `%LOCALAPPDATA%\MyPowerTools`,
and verifies `mpt-capture.exe` only when staged. Pass `-SkipProcessStop -NoOpenShell`
for isolated offline verification or `-DryRun` to inspect the plan without writing disk.

## Installer & Upgrade Flow

- `MyPowerTools.iss`: Inno Setup 6 wrapper sharing the legacy `AppId` and `SetupMutex`
  so upgrades safely stop old `.NET` / Rust processes, back up legacy `.NET` installs to
  `MyPowerTools.__legacy_backup__.<timestamp>`, write `ota-state/installed-release.json`,
  and preserve `%LOCALAPPDATA%\MyPowerTools` user data on both upgrade and uninstall.
- `mpt-updater.exe ui`: native CPUI `=0.4.3` Windows install/upgrade wizard backed by
  the `mpt-updater` Rust crate (`desktop/apps/updater/`), enforcing Ed25519 signature
  verification (`ed25519-dalek`), downgrade protection, explicit user consent, backup +
  rollback, and interrupted transaction recovery.
