#Requires -Version 7.0
# Internal entry point. The public script verifies Git and dispatches to the
# logged-in desktop before coming here. The isolated profile remains the default.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][psobject]$SyncedSource,
    [ValidateSet('Debug', 'Release')][string]$Configuration = 'Debug',
    [switch]$NoRestore,
    [switch]$ReplaceCurrent,
    [switch]$RollbackRust,
    [switch]$RepairRustComponents,
    [switch]$PrepareRustUpdate,
    [string]$RustTargetDir,
    [switch]$NoOpenShell
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
$startScript = Join-Path $root 'scripts/Start-MyPowerTools-Dev.ps1'
if (-not $IsWindows -or $MyInvocation.ScriptName -ne $startScript -or
    $SyncedSource.RepositoryRoot -ne $root -or $SyncedSource.Commit -notmatch '^[0-9a-f]{40}$' -or
    (Get-Process -Id $PID).SessionId -eq 0) {
    throw 'Use scripts/Start-MyPowerTools-Dev.ps1 -Rust in a synchronized checkout.'
}

$desktop = Join-Path $root 'desktop'
$live = Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools'
$transaction = Join-Path $PSScriptRoot 'switch-windows-runtime.ps1'
if ($RepairRustComponents) {
    & $transaction -SyncedSource $SyncedSource -RepairComponents
    return
}
if ($ReplaceCurrent -or $RollbackRust -or $PrepareRustUpdate) {
    if ($NoOpenShell) { throw 'The live switch requires a desktop readiness check.' }
    if ($RollbackRust) {
        & $transaction -SyncedSource $SyncedSource -Rollback
        return
    }
    if ($Configuration -ne 'Release') { throw 'Use -Configuration Release for the live installation.' }
}
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
if ($RustTargetDir) {
    if (-not [IO.Path]::IsPathFullyQualified($RustTargetDir)) { throw 'RustTargetDir must be an absolute path' }
    $env:CARGO_TARGET_DIR = [IO.Path]::GetFullPath($RustTargetDir)
}
$env:CARGO_BUILD_JOBS = 7
$env:CARGO_INCREMENTAL = 0
$dev = Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools\rust-dev'
$data = Join-Path $env:LOCALAPPDATA 'MyPowerToolsRustDev'
if ($ReplaceCurrent -or $PrepareRustUpdate) {
    $dev = Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools.native-staging'
    $data = Join-Path $env:LOCALAPPDATA 'MyPowerTools'
}
$service = 'mypowertools.rust-dev.services'
$hostPipe = 'mypowertools.rust-dev.hostcontrol'
$spec = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'layout-spec.json') | ConvertFrom-Json
$names = @($spec.rootExecutables) + @($spec.optionalRootExecutables)
$record = Join-Path $dev 'dev-update.manifest.json'
$target = if ($env:CARGO_TARGET_DIR) { [IO.Path]::GetFullPath($env:CARGO_TARGET_DIR) } else { Join-Path $desktop 'target' }
$built = Join-Path $target $Configuration.ToLowerInvariant()
$build = @('build','--locked','--target-dir',$target,'--features','mpt-screenshot/capture-bin')
foreach ($name in $names) {
    if ($name -notmatch '^[a-zA-Z0-9-]+\.exe$') { throw 'Invalid desktop binary name' }
    $build += @('--bin', [IO.Path]::GetFileNameWithoutExtension($name))
}
if ($NoRestore) { $build += '--offline' }
if ($Configuration -eq 'Release') { $build += '--release' }
Push-Location -LiteralPath $desktop
try {
    & cargo @build
    if ($LASTEXITCODE -ne 0) { throw "Rust desktop build failed with code $LASTEXITCODE" }
} finally { Pop-Location }

# A long build must not silently pick up edits made after the initial check.
$confirmed = if ($SyncedSource.Upstream -like 'local-only/*') {
    & (Join-Path $PSScriptRoot 'assert-local-checkout.ps1') -Commit $SyncedSource.Commit
} else {
    & (Join-Path $root 'scripts/Assert-DevSourceSynced.ps1')
}
if ($confirmed.Commit -ne $SyncedSource.Commit) { throw 'Source changed while building Rust Dev' }
foreach ($path in @((Split-Path -Parent $dev),$dev,$data)) {
    [void][IO.Directory]::CreateDirectory($path)
    if ((Get-Item -LiteralPath $path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing linked Dev directory $path"
    }
}
$lease = [IO.File]::Open((Join-Path $dev 'update.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
try {
    $tag = 'app-' + $confirmed.Commit.Substring(0,12) + '-' + $Configuration.ToLowerInvariant()
    $dest = Join-Path $dev $tag
    $receipt = Join-Path $dest 'dev-update.manifest.json'
    $next = [ordered]@{
        schemaVersion = 1
        runtime = 'rust-native'
        dotnetRequired = $false
        sourceCommit = $confirmed.Commit
        sourceUpstream = $confirmed.Upstream
        configuration = $Configuration
        appSubdir = $tag
        dataRoot = $data
        deployedAtUtc = [DateTimeOffset]::UtcNow.ToString('o')
        files = [ordered]@{}
    }
    foreach ($name in $names) {
        $binary = Get-Item -LiteralPath (Join-Path $built $name)
        if ($binary.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Linked output $name" }
        $next.files[$name] = (Get-FileHash -Algorithm SHA256 -LiteralPath $binary.FullName).Hash
    }
    # An earlier successful activation moves the verified binaries into the
    # live root and leaves an empty staging directory. Allow reinstalling
    # that same revision without reusing an old or partial receipt.
    if ((Test-Path -LiteralPath $dest) -and !(Test-Path -LiteralPath $receipt)) {
        $entry = Get-Item -LiteralPath $dest -Force
        if ($entry.FullName -ne $dest -or $entry.Parent.FullName -ne $dev -or
            $entry.Name -notmatch '^app-[0-9a-f]{12}-(release|debug)$' -or
            ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Unsafe empty stage path' }
        # TransferMcp/Server moves into the live installation. Its empty
        # parent is the only valid remainder for the same-commit reinstall.
        $leftover = Join-Path $dest 'TransferMcp'
        if (Test-Path -LiteralPath $leftover) {
            $item = Get-Item -LiteralPath $leftover -Force
            if (!$item.PSIsContainer -or $item.FullName -ne $leftover -or
                ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Unexpected install remainder' }
            [IO.Directory]::Delete($leftover, $false)
        }
        [IO.Directory]::Delete($dest, $false)
    }
    if (-not (Test-Path -LiteralPath $dest)) {
        # Only the release binaries are staged. The cargo cache stays outside
        # the install tree and contains private dependency build artifacts.
        $scratch = Join-Path $dev ('input-' + [Guid]::NewGuid().ToString('N'))
        [void][IO.Directory]::CreateDirectory($scratch)
        try {
            foreach ($name in $names) {
                [IO.File]::Copy((Join-Path $built $name), (Join-Path $scratch $name))
            }
            $stage = Join-Path $PSScriptRoot 'stage-windows-release.ps1'
            $null = & $stage -BinaryDir $scratch -OutputDir $dest -Version '2.0.0' -Channel local -SkipManifest
            $next | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $receipt -Encoding utf8NoBOM
        } finally {
            if ((Split-Path -Parent $scratch) -eq $dev -and
                (Split-Path -Leaf $scratch) -match '^input-[0-9a-f]{32}$') {
                foreach ($name in $names) { [IO.File]::Delete((Join-Path $scratch $name)) }
                [IO.Directory]::Delete($scratch, $false)
            }
        }
    }
    if ((Get-Item -LiteralPath $dest -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Refusing linked application directory $dest"
    }
    $installed = Get-Content -Raw -LiteralPath $receipt | ConvertFrom-Json -AsHashtable
    if ($installed.sourceCommit -ne $next.sourceCommit -or $installed.runtime -ne 'rust-native') {
        throw 'Rust Dev receipt does not match this checkout'
    }
    foreach ($name in $names) {
        $file = Get-Item -LiteralPath (Join-Path $dest $name)
        if (($file.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $next.files[$name] -ne $installed.files[$name] -or
            (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash -ne $installed.files[$name]) {
            throw "Damaged Rust Dev binary $name"
        }
    }
    if ($PrepareRustUpdate -or $ReplaceCurrent) {
        $psi = [Diagnostics.ProcessStartInfo]::new()
        $psi.FileName = Join-Path $dest 'mpt-maintenance.exe'
        $psi.WorkingDirectory = $dest
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $psi.StandardOutputEncoding = $psi.StandardErrorEncoding = [Text.Encoding]::UTF8
        $psi.ArgumentList.Add('--preflight')
        $check = [Diagnostics.Process]::Start($psi)
        try {
            if (!$check.WaitForExit(15000)) { $check.Kill(); throw 'Installer preflight timeout' }
            if ($check.ExitCode -ne 0) { throw "Installer preflight failed $($check.ExitCode) $($check.StandardError.ReadToEnd())" }
            $mode = $check.StandardOutput.ReadToEnd().Trim()
            if ($mode -notin 'first-install','reuse') { throw 'Invalid installer state' }
            Write-Host "Verified $($names.Count) native programs, maintenance mode $mode."
        } finally { $check.Dispose() }
        & (Join-Path $PSScriptRoot 'prepare-native-tools.ps1') -AppRoot $live -RepoRoot $root -CheckOnly
        & (Join-Path $PSScriptRoot 'prepare-personal-audio.ps1') -RepoRoot $root -CheckOnly
        if ($PrepareRustUpdate) { return }
        & $transaction -SyncedSource $confirmed -Staged $dest
        return
    }
    if (Test-Path -LiteralPath $record) {
        $prior = Get-Content -Raw -LiteralPath $record | ConvertFrom-Json -AsHashtable
        if ($prior.appSubdir -notmatch '^app-[a-f0-9]{12}-(debug|release)$' -or $prior.dataRoot -ne $data) {
            throw 'Unrecognized Dev receipt'
        }
        $old = Join-Path $dev $prior.appSubdir
        if ($old -ne $dest) {
            $shells = @(Get-Process -Name MyPowerTools -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -eq (Join-Path $old 'MyPowerTools.exe') })
            foreach ($shell in $shells) {
                if (-not $shell.CloseMainWindow() -or -not $shell.WaitForExit(10000)) {
                    throw 'Rust Dev window is busy. Kept the previous build running.'
                }
            }
            $cores = @(Get-Process -Name mpt-core -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -eq (Join-Path $old 'mpt-core.exe') })
            if ($cores.Count) {
                & (Join-Path $dest 'mpt.exe') service shutdown --service-endpoint $service --data-root $data
                if ($LASTEXITCODE -ne 0) { throw 'Rust Dev service shutdown failed' }
                foreach ($core in $cores) {
                    if (-not $core.WaitForExit(30000)) { throw 'Rust Dev is waiting on active workers' }
                }
            }
        }
    }
    $nextRecord = $record + '.next'
    [IO.File]::Copy($receipt, $nextRecord, $true)
    [IO.File]::Move($nextRecord, $record, $true)
    $entry = if ($NoOpenShell) { 'mpt-core.exe' } else { 'MyPowerTools.exe' }
    $exe = Join-Path $dest $entry
    $started = $null
    if (-not $NoOpenShell -or -not (Get-Process -Name mpt-core -ErrorAction SilentlyContinue | Where-Object Path -eq $exe)) {
        $info = [Diagnostics.ProcessStartInfo]::new()
        $info.FileName = $exe
        $info.WorkingDirectory = $dest
        $info.UseShellExecute = $false
        $info.CreateNoWindow = [bool]$NoOpenShell
        $info.Environment['MPT_DATA_ROOT'] = $data
        $info.Environment['MPT_RUST_DEV'] = '1'
        $info.Environment['MPT_HOSTCONTROL_ENDPOINT'] = $hostPipe
        $info.Environment['MPT_ENDPOINT_ADDRESS'] = $hostPipe
        $info.Environment['MPT_SERVICEMANAGER_ENDPOINT'] = $service
        $info.Environment['MPT_SHELL_PIPE'] = 'MyPowerTools.CPUI.RustDev'
        $started = [Diagnostics.Process]::Start($info)
    }
    $deadline = [DateTimeOffset]::UtcNow.AddSeconds(30)
    do {
        $coreProcess = Get-Process -Name mpt-core -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq (Join-Path $dest 'mpt-core.exe') } | Select-Object -First 1
        $windowProcess = Get-Process -Name MyPowerTools -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq (Join-Path $dest 'MyPowerTools.exe') -and $_.MainWindowHandle } | Select-Object -First 1
        if ($coreProcess -and ($NoOpenShell -or $windowProcess)) {
            & (Join-Path $dest 'mpt.exe') service list --service-endpoint $service --data-root $data --json *> $null
            if ($LASTEXITCODE -eq 0) {
                Write-Host "Rust Dev is ready. Commit $($confirmed.Commit) core $($coreProcess.Id) layout $dest"
                return
            }
        }
        if ($started -and $started.HasExited -and $started.ExitCode -ne 0) {
            throw "Rust Dev exited early with code $($started.ExitCode). See $data\logs."
        }
        Start-Sleep -Milliseconds 250
    } while ([DateTimeOffset]::UtcNow -lt $deadline)
    throw "Rust Dev did not become ready. See $data\logs."
} finally { $lease.Dispose() }
