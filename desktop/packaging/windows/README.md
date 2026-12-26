# MyPowerTools Windows packaging

## What ships

`layout-spec.json` lists the ten required Windows x64 executables. The CPUI desktop, resident core, command line, broker, remap helper, transfer MCP, web host, updater, screenshot tool and maintenance client are native Rust programs. The screenshot and maintenance binaries are required on every new build. Existing eight- and nine-program native builds are recognized as upgrade sources.

`stage-windows-release.ps1` validates an isolated directory of release binaries and writes a flat native payload. Keep the Cargo cache, PDBs, build tools, user data and signing material outside it. The offline Python and Android assets have their own staging directory. The full Windows installer needs both directories.

## Build and verify

Build from `desktop` with the pinned Rust toolchain. Use the repository's synchronized checkout and public deployment script for local installation.

```powershell
$spec = Get-Content -Raw -LiteralPath .\packaging\windows\layout-spec.json | ConvertFrom-Json
$bins = foreach ($name in $spec.rootExecutables) {
    '--bin'
    [IO.Path]::GetFileNameWithoutExtension($name)
}
cargo build --release --locked --features mpt-screenshot/capture-bin @bins
cargo test --workspace --all-features --all-targets --no-fail-fast --locked
```

From the repository root, point `$binDir` at a clean directory containing just the ten binaries. Supply local cache paths for an offline build. Use a fresh output directory for each job.

```powershell
$win = '.\desktop\packaging\windows'
& "$win\stage-windows-release.ps1" -BinaryDir $binDir -OutputDir $nativeDir -Version $version -Channel local
& '.\scripts\stage-tool-runtimes.ps1' -Offline -PublishRoot $runtimeDir -PythonRuntimeSource $pythonDir -DoubaoVenvSource $doubaoDir -PlatformToolsSource $platformTools
& "$win\test-runtime-layout.ps1" -SelfTest
& "$win\test-runtime-layout.ps1" -Root $runtimeDir
& "$win\test-staging-paths.ps1"
& $iscc "/DMyAppVersion=$version" "/DMyStagedDir=$nativeDir" "/DMyRuntimeDir=$runtimeDir" "/DMyOutputDir=$outDir" "/DMyReleaseChannel=local" "$win\MyPowerTools.iss"
```

Use absolute paths with Inno Setup. The local channel is for verification. The release stage refuses .NET artifacts and links. Runtime verification checks the separate offline dependency tree for unwanted files, credentials, missing entry points, managed binaries and reparse points.

For local use, an optional personal AudioRelay cache can live in ignored `artifacts/runtime-cache/AudioRelay-0.27.5/app`. The development installer checks its content against the pinned set of unmodified application files before placing it alongside MPT in the current user's Programs directory. It preserves an existing client and excludes the driver installer. AudioRelay has its own runtime and is excluded from MPT packages and OTA payloads.

## Windows enrollment

The installer runs as the interactive user. During the first installation it starts `mpt-maintenance.exe --ensure` and waits for Windows consent. Windows registers `MyPowerToolsMaintenance` in the Service Control Manager as an on-demand LocalService program. It exits when the check finishes. It accepts no arbitrary service arguments. The current user can query and start this fixed service. No password or administrator token is stored.

Later installations select `--update` when either an installed maintenance client or a protected enrollment record exists. That entry point cannot launch an elevation dialog. The maintenance service verifies the enrollment, existing image, installation owner and protected sequence. A broken registration stops the replacement before the current desktop is closed. `--status` reports only enrollment state and sequence. `--preflight` is read-only.

A regular desktop update replaces files under the user's Programs directory. Only an authentic newer maintenance package can replace the component inside the service-controlled payload directory. The initial bootstrap stays fixed. To prepare a new package, use the separate offline packaging binary.

```text
mpt-maintenance-envelope prepare <image> <sequence> <new-header>
mpt-maintenance-envelope assemble <image> <sequence> <detached-signature> <new-package>
```

Sign the exact 52-byte header with the release team's existing Ed25519 signing workflow. Supply the binary 64-byte detached signature to `assemble`. Pass the resulting file to `stage-windows-release.ps1 -MaintenancePackage` alongside the matching executable. The native client and the service each verify the signed header and payload. A local build without a newly signed package retains the already enrolled protected version.

## Local operation and recovery

Use `scripts/Start-MyPowerTools-Dev.ps1 -Rust -Configuration Release -PrepareRustUpdate` to build, verify the ten hashes and check the planned installation mode without switching applications or requesting elevation. The corresponding `-ReplaceCurrent` action stops the installed application after preflight, preserves the user's profile and transfer identity, restores active services, and checks the live desktop. A failed live switch restores the previous application. Use `-RollbackRust` for an explicit rollback. `-RepairRustComponents` restores shared runtime assets using the recorded installation transaction.

The standard Inno installer retains the existing AppId. It keeps the user's data directory and previous startup preferences. Signed OTA updates reopen the desktop or resident core when that process was closed by the update. An incomplete rollback leaves a transaction marker for recovery.
