#requires -Version 7.0
<#
.SYNOPSIS
  Runs the MyPowerTools Rust desktop quality gate on Windows (read-only, least privilege).

.DESCRIPTION
  Wraps `mpt-quality` with hidden console process execution (A1.16 compliant).
  Never deploys, terminates processes, registers persistent tasks/services, or
  launches any installed MyPowerTools application.
#>
[CmdletBinding()]
param(
    [ValidateSet('OfflineCheck', 'Snapshot', 'Measure', 'Compare', 'AuditRelease', 'Gate')]
    [string]$Mode = 'OfflineCheck',
    [string]$RepoRoot = '',
    [string]$ManifestPath = '',
    [string]$OutputPath = '',
    [string]$TargetRoot = '',
    [ValidateSet('idle-baseline', 'shell-visible', 'shell-hidden', 'shell-closed', 'webview-active', 'custom')]
    [string]$Scenario = 'idle-baseline',
    [double]$WarmupSecs = 60,
    [double]$DurationSecs = 120,
    [double]$IntervalSecs = 5,
    [string]$ReleaseDir = '',
    [string]$BaselineReport = '',
    [string]$CandidateReport = '',
    [string]$MarkdownOutput = '',
    [ValidateSet('ci-offline', 'windows-release', 'macos-release', 'full-release')]
    [string]$Profile = 'ci-offline',
    [string]$WorkspaceReport = '',
    [string]$ReleaseAuditReport = '',
    [string]$IdleBaselineReport = '',
    [string]$ShellVisibleReport = '',
    [string]$ShellHiddenReport = '',
    [string]$ShellClosedReport = '',
    [string]$Nav100Report = '',
    [string]$Soak24hReport = '',
    [string[]]$AcceptSnapshotError = @(),
    [string]$AcceptSnapshotErrorReason = '',
    [switch]$EnforceResident,
    [switch]$AllowDiagnostic,
    [switch]$RunTests,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ([string]::IsNullOrWhiteSpace($RepoRoot)) {
    $RepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
}
if ([string]::IsNullOrWhiteSpace($ManifestPath)) {
    $ManifestPath = Join-Path $RepoRoot 'desktop\quality\Cargo.toml'
}

function Invoke-HiddenCommand {
    param(
        [Parameter(Mandatory)] [string]$FilePath,
        [Parameter(Mandatory)] [string[]]$ArgumentList
    )
    if ($DryRun) {
        Write-Host ("[dry-run] {0} {1}" -f $FilePath, ($ArgumentList -join ' '))
        return 0
    }
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $FilePath
    $psi.WorkingDirectory = $RepoRoot
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    foreach ($arg in $ArgumentList) {
        [void]$psi.ArgumentList.Add($arg)
    }
    $proc = [Diagnostics.Process]::Start($psi)
    if ($null -eq $proc) {
        throw "Failed to start $FilePath"
    }
    try {
        $stdoutTask = $proc.StandardOutput.ReadToEndAsync()
        $stderrTask = $proc.StandardError.ReadToEndAsync()
        $proc.WaitForExit()
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        if (-not [string]::IsNullOrEmpty($stdout)) { Write-Host -NoNewline $stdout }
        if (-not [string]::IsNullOrEmpty($stderr)) { [Console]::Error.Write($stderr) }
        return [int]$proc.ExitCode
    }
    finally {
        $proc.Dispose()
    }
}

function Add-ErrorAcceptanceArgs {
    param([Collections.Generic.List[string]]$ArgList)
    foreach ($kind in $AcceptSnapshotError) {
        if (-not [string]::IsNullOrWhiteSpace($kind)) {
            $ArgList.Add('--accept-snapshot-error')
            $ArgList.Add($kind)
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($AcceptSnapshotErrorReason)) {
        $ArgList.Add('--accept-snapshot-error-reason')
        $ArgList.Add($AcceptSnapshotErrorReason)
    }
}

if ($RunTests) {
    $testExit = Invoke-HiddenCommand -FilePath 'cargo' -ArgumentList @(
        'test', '--offline', '--manifest-path', $ManifestPath
    )
    if ($testExit -ne 0) {
        exit $testExit
    }
}

$toolArgs = [Collections.Generic.List[string]]::new()
$toolArgs.Add('run')
$toolArgs.Add('--offline')
$toolArgs.Add('--quiet')
$toolArgs.Add('--manifest-path')
$toolArgs.Add($ManifestPath)
$toolArgs.Add('--')

switch ($Mode) {
    'OfflineCheck' {
        $toolArgs.Add('check-workspace')
        $toolArgs.Add('--repo-root')
        $toolArgs.Add($RepoRoot)
        if (-not [string]::IsNullOrWhiteSpace($OutputPath)) {
            $toolArgs.Add('--output')
            $toolArgs.Add($OutputPath)
        }
    }
    'Snapshot' {
        $toolArgs.Add('snapshot')
        $toolArgs.Add('--no-elevate')
        if (-not [string]::IsNullOrWhiteSpace($TargetRoot)) {
            $toolArgs.Add('--target-root')
            $toolArgs.Add($TargetRoot)
        }
        if (-not [string]::IsNullOrWhiteSpace($OutputPath)) {
            $toolArgs.Add('--output')
            $toolArgs.Add($OutputPath)
        }
        Add-ErrorAcceptanceArgs -ArgList $toolArgs
    }
    'Measure' {
        if ([string]::IsNullOrWhiteSpace($OutputPath)) {
            throw '-OutputPath is required for -Mode Measure.'
        }
        $toolArgs.Add('measure')
        $toolArgs.Add('--no-elevate')
        $toolArgs.Add('--scenario')
        $toolArgs.Add($Scenario)
        $toolArgs.Add('--warmup-secs')
        $toolArgs.Add([string]$WarmupSecs)
        $toolArgs.Add('--duration-secs')
        $toolArgs.Add([string]$DurationSecs)
        $toolArgs.Add('--interval-secs')
        $toolArgs.Add([string]$IntervalSecs)
        $toolArgs.Add('--output')
        $toolArgs.Add($OutputPath)
        if (-not [string]::IsNullOrWhiteSpace($TargetRoot)) {
            $toolArgs.Add('--target-root')
            $toolArgs.Add($TargetRoot)
        }
        if ($EnforceResident) { $toolArgs.Add('--enforce-resident') }
        if ($AllowDiagnostic) { $toolArgs.Add('--allow-diagnostic') }
        Add-ErrorAcceptanceArgs -ArgList $toolArgs
    }
    'Compare' {
        if ([string]::IsNullOrWhiteSpace($BaselineReport) -or [string]::IsNullOrWhiteSpace($CandidateReport)) {
            throw '-BaselineReport and -CandidateReport are required for -Mode Compare.'
        }
        $toolArgs.Add('compare')
        $toolArgs.Add('--baseline')
        $toolArgs.Add($BaselineReport)
        $toolArgs.Add('--candidate')
        $toolArgs.Add($CandidateReport)
        if (-not [string]::IsNullOrWhiteSpace($OutputPath)) {
            $toolArgs.Add('--output')
            $toolArgs.Add($OutputPath)
        }
        if (-not [string]::IsNullOrWhiteSpace($MarkdownOutput)) {
            $toolArgs.Add('--markdown-output')
            $toolArgs.Add($MarkdownOutput)
        }
        if ($AllowDiagnostic) { $toolArgs.Add('--allow-diagnostic') }
    }
    'AuditRelease' {
        if ([string]::IsNullOrWhiteSpace($ReleaseDir)) {
            throw '-ReleaseDir is required for -Mode AuditRelease.'
        }
        $toolArgs.Add('audit-release')
        $toolArgs.Add('--release-dir')
        $toolArgs.Add($ReleaseDir)
        $toolArgs.Add('--platform')
        $toolArgs.Add('windows')
        $toolArgs.Add('--strict')
        if (-not [string]::IsNullOrWhiteSpace($OutputPath)) {
            $toolArgs.Add('--output')
            $toolArgs.Add($OutputPath)
        }
    }
    'Gate' {
        $toolArgs.Add('gate')
        $toolArgs.Add('--profile')
        $toolArgs.Add($Profile)
        if (-not [string]::IsNullOrWhiteSpace($WorkspaceReport)) { $toolArgs.Add('--workspace-report'); $toolArgs.Add($WorkspaceReport) }
        if (-not [string]::IsNullOrWhiteSpace($ReleaseAuditReport)) { $toolArgs.Add('--release-audit'); $toolArgs.Add($ReleaseAuditReport) }
        if (-not [string]::IsNullOrWhiteSpace($IdleBaselineReport)) { $toolArgs.Add('--idle-baseline'); $toolArgs.Add($IdleBaselineReport) }
        if (-not [string]::IsNullOrWhiteSpace($ShellVisibleReport)) { $toolArgs.Add('--shell-visible'); $toolArgs.Add($ShellVisibleReport) }
        if (-not [string]::IsNullOrWhiteSpace($ShellHiddenReport)) { $toolArgs.Add('--shell-hidden'); $toolArgs.Add($ShellHiddenReport) }
        if (-not [string]::IsNullOrWhiteSpace($ShellClosedReport)) { $toolArgs.Add('--shell-closed'); $toolArgs.Add($ShellClosedReport) }
        if (-not [string]::IsNullOrWhiteSpace($Nav100Report)) { $toolArgs.Add('--nav-100'); $toolArgs.Add($Nav100Report) }
        if (-not [string]::IsNullOrWhiteSpace($Soak24hReport)) { $toolArgs.Add('--soak-24h'); $toolArgs.Add($Soak24hReport) }
        if ($AllowDiagnostic) { $toolArgs.Add('--allow-diagnostic') }
        if (-not [string]::IsNullOrWhiteSpace($OutputPath)) { $toolArgs.Add('--output'); $toolArgs.Add($OutputPath) }
    }
}

$exitCode = Invoke-HiddenCommand -FilePath 'cargo' -ArgumentList $toolArgs.ToArray()
exit $exitCode
