#requires -Version 7.0
<#
.SYNOPSIS
  A/B performance comparison wrapper for Windows.

.DESCRIPTION
  Runs either a single read-only capture (`MeasureSide`) or compares baseline vs
  candidate measurement JSONs (`Compare`) with Markdown and JSON output.
  Never launches, kills, persists, or deploys any application.
#>
[CmdletBinding()]
param(
    [ValidateSet('MeasureSide', 'Compare')]
    [string]$Mode = 'Compare',
    [string]$BaselineReport = '',
    [string]$CandidateReport = '',
    [string]$OutputJson = '',
    [string]$OutputMarkdown = '',
    [ValidateSet('idle-baseline', 'shell-visible', 'shell-hidden', 'shell-closed', 'webview-active', 'custom')]
    [string]$Scenario = 'idle-baseline',
    [double]$WarmupSecs = 60,
    [double]$DurationSecs = 120,
    [double]$IntervalSecs = 5,
    [string]$TargetRoot = '',
    [switch]$AllowDiagnostic,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$gateScript = Join-Path $PSScriptRoot 'run-quality-gate.ps1'

if ($Mode -eq 'MeasureSide') {
    if ([string]::IsNullOrWhiteSpace($OutputJson)) {
        throw '-OutputJson is required for -Mode MeasureSide.'
    }
    $params = @{
        Mode         = 'Measure'
        Scenario     = $Scenario
        WarmupSecs   = $WarmupSecs
        DurationSecs = $DurationSecs
        IntervalSecs = $IntervalSecs
        OutputPath   = $OutputJson
    }
    if (-not [string]::IsNullOrWhiteSpace($TargetRoot)) { $params.TargetRoot = $TargetRoot }
    if ($AllowDiagnostic) { $params.AllowDiagnostic = $true }
    if ($DryRun) { $params.DryRun = $true }
    & $gateScript @params
    exit $LASTEXITCODE
}

if ([string]::IsNullOrWhiteSpace($BaselineReport) -or [string]::IsNullOrWhiteSpace($CandidateReport)) {
    throw '-BaselineReport and -CandidateReport are required for -Mode Compare.'
}

$cmpParams = @{
    Mode            = 'Compare'
    BaselineReport  = $BaselineReport
    CandidateReport = $CandidateReport
}
if (-not [string]::IsNullOrWhiteSpace($OutputJson)) { $cmpParams.OutputPath = $OutputJson }
if (-not [string]::IsNullOrWhiteSpace($OutputMarkdown)) { $cmpParams.MarkdownOutput = $OutputMarkdown }
if ($AllowDiagnostic) { $cmpParams.AllowDiagnostic = $true }
if ($DryRun) { $cmpParams.DryRun = $true }
& $gateScript @cmpParams
exit $LASTEXITCODE
