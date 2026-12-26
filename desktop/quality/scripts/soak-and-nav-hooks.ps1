#requires -Version 7.0
<#
.SYNOPSIS
  100-navigation and 24-hour soak hook helper (single-shot, non-persistent).

.DESCRIPTION
  Initializes a soak plan, records one read-only checkpoint from an existing
  measurement JSON, or analyzes completed navigation/soak captures. Never creates
  scheduled tasks, background daemons, or startup entries, and never launches or
  kills MyPowerTools.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('NavAnalyze', 'SoakInit', 'SoakCheckpoint', 'SoakAnalyze')]
    [string]$Action,
    [string]$ManifestPath = '',
    [string]$InputFile = '',
    [string]$PlanOutput = '',
    [string]$CheckpointFile = '',
    [string]$OutputPath = '',
    [ValidateSet('idle-baseline', 'shell-visible', 'shell-hidden', 'shell-closed', 'webview-active', 'custom')]
    [string]$Scenario = 'idle-baseline',
    [switch]$AllowDiagnostic,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\..'))
if ([string]::IsNullOrWhiteSpace($ManifestPath)) {
    $ManifestPath = Join-Path $repoRoot 'desktop\quality\Cargo.toml'
}

$argsList = [Collections.Generic.List[string]]::new()
$argsList.Add('run'); $argsList.Add('--offline'); $argsList.Add('--quiet')
$argsList.Add('--manifest-path'); $argsList.Add($ManifestPath); $argsList.Add('--')

switch ($Action) {
    'NavAnalyze' {
        if ([string]::IsNullOrWhiteSpace($InputFile)) { throw '-InputFile is required for NavAnalyze.' }
        $argsList.Add('nav-hook'); $argsList.Add('--input'); $argsList.Add($InputFile)
    }
    'SoakInit' {
        if ([string]::IsNullOrWhiteSpace($PlanOutput) -or [string]::IsNullOrWhiteSpace($CheckpointFile)) {
            throw '-PlanOutput and -CheckpointFile are required for SoakInit.'
        }
        $argsList.Add('soak-hook'); $argsList.Add('--mode'); $argsList.Add('init')
        $argsList.Add('--plan-output'); $argsList.Add($PlanOutput)
        $argsList.Add('--checkpoint-file'); $argsList.Add($CheckpointFile)
        $argsList.Add('--scenario'); $argsList.Add($Scenario)
    }
    'SoakCheckpoint' {
        if ([string]::IsNullOrWhiteSpace($InputFile) -or [string]::IsNullOrWhiteSpace($CheckpointFile)) {
            throw '-InputFile and -CheckpointFile are required for SoakCheckpoint.'
        }
        $argsList.Add('soak-hook'); $argsList.Add('--mode'); $argsList.Add('checkpoint')
        $argsList.Add('--input-report'); $argsList.Add($InputFile)
        $argsList.Add('--checkpoint-file'); $argsList.Add($CheckpointFile)
    }
    'SoakAnalyze' {
        if ([string]::IsNullOrWhiteSpace($CheckpointFile)) {
            throw '-CheckpointFile is required for SoakAnalyze.'
        }
        $argsList.Add('soak-hook'); $argsList.Add('--mode'); $argsList.Add('analyze')
        $argsList.Add('--checkpoint-file'); $argsList.Add($CheckpointFile)
    }
}

if ($AllowDiagnostic -and $Action -ne 'SoakInit' -and $Action -ne 'SoakCheckpoint') {
    $argsList.Add('--allow-diagnostic')
}
if (-not [string]::IsNullOrWhiteSpace($OutputPath)) {
    $argsList.Add('--output'); $argsList.Add($OutputPath)
}

if ($DryRun) {
    Write-Host ("[dry-run] cargo {0}" -f ($argsList -join ' '))
    exit 0
}

$psi = [Diagnostics.ProcessStartInfo]::new()
$psi.FileName = 'cargo'
$psi.WorkingDirectory = $repoRoot
$psi.UseShellExecute = $false
$psi.CreateNoWindow = $true
$psi.RedirectStandardOutput = $true
$psi.RedirectStandardError = $true
foreach ($a in $argsList) { [void]$psi.ArgumentList.Add($a) }
$proc = [Diagnostics.Process]::Start($psi)
if ($null -eq $proc) { throw 'Failed to start cargo.' }
try {
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $proc.WaitForExit()
    $out = $outTask.GetAwaiter().GetResult()
    $err = $errTask.GetAwaiter().GetResult()
    if (-not [string]::IsNullOrEmpty($out)) { Write-Host -NoNewline $out }
    if (-not [string]::IsNullOrEmpty($err)) { [Console]::Error.Write($err) }
    exit [int]$proc.ExitCode
}
finally {
    $proc.Dispose()
}
