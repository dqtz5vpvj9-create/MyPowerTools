<#
.SYNOPSIS
Builds and starts the MyPowerTools development overlay on the complete Windows installation.

.DESCRIPTION
This entry point delegates all updates to update-windows-dev.ps1. The running Shell, Runner,
modules, runtimes, service units, broker, and ServiceManager stay in the canonical installed
layout. The repository supplies development build inputs only.

.EXAMPLE
pwsh.exe -NoLogo -NoProfile -NonInteractive -File scripts\Start-MyPowerTools-Dev.ps1

.EXAMPLE
pwsh.exe -NoLogo -NoProfile -NonInteractive -File scripts\Start-MyPowerTools-Dev.ps1 -Scope Tools -ToolId paste-image
#>
[CmdletBinding()]
param(
    [ValidateSet('Core', 'Shell', 'Tools')]
    [string]$Scope = 'Core',
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Debug',
    [string[]]$ToolId = @(),
    [switch]$Rust,
    [switch]$ReplaceCurrent,
    [switch]$RollbackRust,
    [string]$RustTargetDir,
    [ValidatePattern('^[0-9a-f]{40}
    [switch]$NoRestore,
    [switch]$NoOpenShell,
    [switch]$SkipArtifactsCheck
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Set-StrictMode -Version Latest

try {
    # Deployment rule (AGENTS.md "部署铁律"): only build and deploy from a checkout that exactly
    # matches the shared repository. This runs before the desktop-session hand-off as well.
    if ($RustLocalCommit) {
        if (-not $Rust -or -not ($ReplaceCurrent -or $RollbackRust) -or $Scope -ne 'Core' -or $ToolId.Count) {
            throw 'A local commit is supported only for native installation and recovery.'
        }
        $syncedSource = & (Join-Path $PSScriptRoot '../desktop/packaging/windows/assert-local-checkout.ps1') -Commit $RustLocalCommit
    } else {
        $syncedSource = & (Join-Path $PSScriptRoot 'Assert-DevSourceSynced.ps1')
    }
    $needsDesktopDispatch = (Get-Process -Id $PID).SessionId -eq 0
    if (-not $needsDesktopDispatch) {
        try {
            if (-not ('MptDesktopNameProbe' -as [type])) {
                Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class MptDesktopNameProbe {
    [DllImport("user32.dll")] private static extern IntPtr GetThreadDesktop(uint dwThreadId);
    [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern bool GetUserObjectInformation(IntPtr hObj, int nIndex, StringBuilder pvInfo, int nLength, out int lpnLengthNeeded);
    public static string CurrentDesktopName() {
        var sb = new StringBuilder(256);
        int needed;
        return GetUserObjectInformation(GetThreadDesktop(GetCurrentThreadId()), 2, sb, sb.Capacity * 2, out needed) ? sb.ToString() : "";
    }
}
"@
            }
            $desktopName = [MptDesktopNameProbe]::CurrentDesktopName()
            if (-not [string]::IsNullOrWhiteSpace($desktopName) -and
                -not [string]::Equals($desktopName, 'Default', [StringComparison]::OrdinalIgnoreCase)) {
                $needsDesktopDispatch = $true
            }
        }
        catch { }
    }
    if ($needsDesktopDispatch) {
        $forwardedParameters = @{}
        foreach ($key in $PSBoundParameters.Keys) { $forwardedParameters[$key] = $PSBoundParameters[$key] }
        & (Join-Path $PSScriptRoot 'Invoke-InteractiveDevUpdate.ps1') -UpdateParameters $forwardedParameters
        exit $LASTEXITCODE
    }
    $repositoryRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
    $installRoot = [IO.Path]::GetFullPath(
        (Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools'))
    if (($ReplaceCurrent -or $RollbackRust -or $RustTargetDir) -and -not $Rust) {
        throw 'The native deployment options require -Rust.'
    }
    if ($ReplaceCurrent -and $RollbackRust) { throw 'Select only one deployment action.' }
    if ($Rust) {
        $nativeDev = Join-Path $repositoryRoot 'desktop/packaging/windows/start-windows-dev-rust.ps1'
        & $nativeDev -SyncedSource $syncedSource -Configuration $Configuration -NoRestore:$NoRestore -NoOpenShell:$NoOpenShell -ReplaceCurrent:$ReplaceCurrent -RollbackRust:$RollbackRust -RustTargetDir $RustTargetDir
        return
    }
    $updateScript = Join-Path $repositoryRoot 'scripts\update-windows-dev.ps1'
    $requiredInstalledPaths = @(
        (Join-Path $installRoot 'MyPowerTools.exe'),
        (Join-Path $installRoot 'Shell\MyPowerTools.Shell.Avalonia.exe'),
        (Join-Path $installRoot 'Runner\MyPowerTools.Runner.exe'),
        (Join-Path $installRoot 'InputRemap\MyPowerTools.InputRemapHost.exe'),
        (Join-Path $installRoot 'modules'),
        (Join-Path $installRoot 'Runtimes'),
        (Join-Path $installRoot 'service-units'),
        (Join-Path $installRoot 'ServiceManager'))

    if (-not (Test-Path -LiteralPath $updateScript -PathType Leaf)) {
        throw "Development update script is missing: $updateScript"
    }

    $missingInstalledPaths = @($requiredInstalledPaths | Where-Object {
        -not (Test-Path -LiteralPath $_)
    })
    if ($missingInstalledPaths.Count -gt 0) {
        throw @"
The complete MyPowerTools installation is required before starting the development overlay.
Missing: $($missingInstalledPaths -join ', ')
Run scripts\install-windows.ps1 once, then use this development shortcut for later updates.
"@
    }

    # A fresh checkout or worktree has no repository SDK feed yet; restore would fail without it.
    $sdkFeed = Join-Path $repositoryRoot 'artifacts\sdk\nuget'
    if (-not (Get-ChildItem -LiteralPath $sdkFeed -Filter '*.nupkg' -ErrorAction SilentlyContinue)) {
        Write-Host '==> Preparing the repository SDK feed for this checkout' -ForegroundColor Cyan
        $prepareSdk = Join-Path $PSScriptRoot 'prepare-focused-test-sdk.ps1'
        try { & $prepareSdk -Configuration $Configuration }
        catch {
            # The first restore into an empty package cache can race once; a second pass is stable.
            & $prepareSdk -Configuration $Configuration
        }
    }

    $updateParameters = @{
        Scope = $Scope
        Configuration = $Configuration
        ToolId = $ToolId
        DataRoot = (Join-Path $env:LOCALAPPDATA 'MyPowerTools')
        NoRestore = $NoRestore.IsPresent
        NoOpenShell = $NoOpenShell.IsPresent
    }
    & $updateScript @updateParameters

    if (-not $SkipArtifactsCheck) {
        # Advisory only: a disk-hygiene warning must never stop the dev overlay.
        try {
            & (Join-Path $repositoryRoot 'scripts\check-artifacts-governance.ps1')
        }
        catch {
            Write-Warning "Artifacts governance check could not run: $($_.Exception.Message)"
        }
    }
}
catch {
    $failureMessage = $_.Exception.Message
    # The headless desktop worker still has a console. Let its catch/finally
    # record the failure and return to the dispatcher without a modal dialog.
    if ([Environment]::GetCommandLineArgs() -contains '-NonInteractive') {
        throw
    }
    if ([Console]::IsOutputRedirected) {
        Write-Error $failureMessage
        exit 1
    }
    try {
        Add-Type -AssemblyName System.Windows.Forms
        [void][System.Windows.Forms.MessageBox]::Show(
            $failureMessage,
            'MyPowerTools 开发版启动失败',
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Error)
    }
    catch {
        Write-Error $failureMessage
    }
    exit 1
}
)][string]$RustLocalCommit,
    [switch]$NoRestore,
    [switch]$NoOpenShell,
    [switch]$SkipArtifactsCheck
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Set-StrictMode -Version Latest

try {
    # Deployment rule (AGENTS.md "部署铁律"): only build and deploy from a checkout that exactly
    # matches the shared repository. This runs before the desktop-session hand-off as well.
    $syncedSource = & (Join-Path $PSScriptRoot 'Assert-DevSourceSynced.ps1')
    $needsDesktopDispatch = (Get-Process -Id $PID).SessionId -eq 0
    if (-not $needsDesktopDispatch) {
        try {
            if (-not ('MptDesktopNameProbe' -as [type])) {
                Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class MptDesktopNameProbe {
    [DllImport("user32.dll")] private static extern IntPtr GetThreadDesktop(uint dwThreadId);
    [DllImport("kernel32.dll")] private static extern uint GetCurrentThreadId();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern bool GetUserObjectInformation(IntPtr hObj, int nIndex, StringBuilder pvInfo, int nLength, out int lpnLengthNeeded);
    public static string CurrentDesktopName() {
        var sb = new StringBuilder(256);
        int needed;
        return GetUserObjectInformation(GetThreadDesktop(GetCurrentThreadId()), 2, sb, sb.Capacity * 2, out needed) ? sb.ToString() : "";
    }
}
"@
            }
            $desktopName = [MptDesktopNameProbe]::CurrentDesktopName()
            if (-not [string]::IsNullOrWhiteSpace($desktopName) -and
                -not [string]::Equals($desktopName, 'Default', [StringComparison]::OrdinalIgnoreCase)) {
                $needsDesktopDispatch = $true
            }
        }
        catch { }
    }
    if ($needsDesktopDispatch) {
        $forwardedParameters = @{}
        foreach ($key in $PSBoundParameters.Keys) { $forwardedParameters[$key] = $PSBoundParameters[$key] }
        & (Join-Path $PSScriptRoot 'Invoke-InteractiveDevUpdate.ps1') -UpdateParameters $forwardedParameters
        exit $LASTEXITCODE
    }
    $repositoryRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
    $installRoot = [IO.Path]::GetFullPath(
        (Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools'))
    if (($ReplaceCurrent -or $RollbackRust -or $RustTargetDir) -and -not $Rust) {
        throw 'The native deployment options require -Rust.'
    }
    if ($ReplaceCurrent -and $RollbackRust) { throw 'Select only one deployment action.' }
    if ($Rust) {
        $nativeDev = Join-Path $repositoryRoot 'desktop/packaging/windows/start-windows-dev-rust.ps1'
        & $nativeDev -SyncedSource $syncedSource -Configuration $Configuration -NoRestore:$NoRestore -NoOpenShell:$NoOpenShell -ReplaceCurrent:$ReplaceCurrent -RollbackRust:$RollbackRust -RustTargetDir $RustTargetDir
        return
    }
    $updateScript = Join-Path $repositoryRoot 'scripts\update-windows-dev.ps1'
    $requiredInstalledPaths = @(
        (Join-Path $installRoot 'MyPowerTools.exe'),
        (Join-Path $installRoot 'Shell\MyPowerTools.Shell.Avalonia.exe'),
        (Join-Path $installRoot 'Runner\MyPowerTools.Runner.exe'),
        (Join-Path $installRoot 'InputRemap\MyPowerTools.InputRemapHost.exe'),
        (Join-Path $installRoot 'modules'),
        (Join-Path $installRoot 'Runtimes'),
        (Join-Path $installRoot 'service-units'),
        (Join-Path $installRoot 'ServiceManager'))

    if (-not (Test-Path -LiteralPath $updateScript -PathType Leaf)) {
        throw "Development update script is missing: $updateScript"
    }

    $missingInstalledPaths = @($requiredInstalledPaths | Where-Object {
        -not (Test-Path -LiteralPath $_)
    })
    if ($missingInstalledPaths.Count -gt 0) {
        throw @"
The complete MyPowerTools installation is required before starting the development overlay.
Missing: $($missingInstalledPaths -join ', ')
Run scripts\install-windows.ps1 once, then use this development shortcut for later updates.
"@
    }

    # A fresh checkout or worktree has no repository SDK feed yet; restore would fail without it.
    $sdkFeed = Join-Path $repositoryRoot 'artifacts\sdk\nuget'
    if (-not (Get-ChildItem -LiteralPath $sdkFeed -Filter '*.nupkg' -ErrorAction SilentlyContinue)) {
        Write-Host '==> Preparing the repository SDK feed for this checkout' -ForegroundColor Cyan
        $prepareSdk = Join-Path $PSScriptRoot 'prepare-focused-test-sdk.ps1'
        try { & $prepareSdk -Configuration $Configuration }
        catch {
            # The first restore into an empty package cache can race once; a second pass is stable.
            & $prepareSdk -Configuration $Configuration
        }
    }

    $updateParameters = @{
        Scope = $Scope
        Configuration = $Configuration
        ToolId = $ToolId
        DataRoot = (Join-Path $env:LOCALAPPDATA 'MyPowerTools')
        NoRestore = $NoRestore.IsPresent
        NoOpenShell = $NoOpenShell.IsPresent
    }
    & $updateScript @updateParameters

    if (-not $SkipArtifactsCheck) {
        # Advisory only: a disk-hygiene warning must never stop the dev overlay.
        try {
            & (Join-Path $repositoryRoot 'scripts\check-artifacts-governance.ps1')
        }
        catch {
            Write-Warning "Artifacts governance check could not run: $($_.Exception.Message)"
        }
    }
}
catch {
    $failureMessage = $_.Exception.Message
    # The headless desktop worker still has a console. Let its catch/finally
    # record the failure and return to the dispatcher without a modal dialog.
    if ([Environment]::GetCommandLineArgs() -contains '-NonInteractive') {
        throw
    }
    if ([Console]::IsOutputRedirected) {
        Write-Error $failureMessage
        exit 1
    }
    try {
        Add-Type -AssemblyName System.Windows.Forms
        [void][System.Windows.Forms.MessageBox]::Show(
            $failureMessage,
            'MyPowerTools 开发版启动失败',
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Error)
    }
    catch {
        Write-Error $failureMessage
    }
    exit 1
}
