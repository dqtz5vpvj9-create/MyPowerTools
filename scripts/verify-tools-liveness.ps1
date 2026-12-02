#requires -Version 7.0
<#
.SYNOPSIS
    Audit the deployed Windows hosts, surface packages and current Runner session logs.
.DESCRIPTION
    Read-only. Run with pwsh -NoProfile -NonInteractive -File scripts/verify-tools-liveness.ps1.
    Package and host/log results are independent. The companion xUnit test exercises CreateSurface.
#>
[CmdletBinding()]
param(
    [string]$InstallRoot = (Join-Path $env:LOCALAPPDATA 'Programs/MyPowerTools'),
    [string]$LogRoot = (Join-Path $env:LOCALAPPDATA 'MyPowerTools/logs')
)

$ErrorActionPreference = 'Stop'
$sharedIssues = [Collections.Generic.List[string]]::new()
$hosts = @{}
$rows = [Collections.Generic.List[object]]::new()
$InstallRoot = [IO.Path]::GetFullPath($InstallRoot)
$modules = Join-Path $InstallRoot 'modules'

foreach ($pair in @{ Runner = 'MyPowerTools.Runner'; Shell = 'MyPowerTools.Shell.Avalonia' }.GetEnumerator()) {
    try {
        $folder = Join-Path $InstallRoot $pair.Key
        $exe = Join-Path $folder ($pair.Value + '.exe')
        $process = @(Get-Process -Name $pair.Value -ErrorAction SilentlyContinue | Where-Object Path -eq $exe)
        if ($process.Count -ne 1) { throw "Expected one visible process from $exe, found $($process.Count)." }
        $hosts[$pair.Key] = $process[0]
        $clr = @($process[0].Modules | Where-Object ModuleName -eq 'coreclr.dll')
        if ($clr.Count -ne 1) { throw 'Cannot inspect the loaded coreclr.dll.' }
        $version = $clr[0].FileVersionInfo
        $config = Get-Content -Raw -LiteralPath (Join-Path $folder ($pair.Value + '.runtimeconfig.json')) | ConvertFrom-Json
        if ($version.ProductMajorPart -ne 10 -and
            !($version.ProductMajorPart -gt 10 -and $config.runtimeOptions.rollForward -eq 'LatestMajor')) {
            throw "Unexpected loaded CLR $($version.ProductVersion) (rollForward=$($config.runtimeOptions.rollForward))."
        }
        Write-Host "$($pair.Key) PID $($process[0].Id), CLR $($version.ProductVersion), started $($process[0].StartTime.ToString('o'))"
    } catch { $sharedIssues.Add("$($pair.Key) - $($_.Exception.Message)") }
}

function Resolve-PackageFile([string]$Directory, [string]$Relative) {
    $parts = $Relative -split '[/\\]'
    if ([string]::IsNullOrWhiteSpace($Relative) -or $Relative.Contains(':') -or
        [IO.Path]::IsPathRooted($Relative) -or '' -in $parts -or '.' -in $parts -or '..' -in $parts) {
        throw "Invalid package-relative path '$Relative'."
    }
    $path = Join-Path $Directory $Relative
    if (!(Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing $path" }
    return $path
}

try {
    $tools = @(Get-ChildItem -LiteralPath $modules -Filter tool.json -Recurse -File | Sort-Object FullName)
    if (!$tools.Count) { throw "No tool.json found in $modules." }
    foreach ($file in $tools) {
        $issues = [Collections.Generic.List[string]]::new()
        $row = [pscustomobject]@{ Tool = [IO.Path]::GetRelativePath($modules, $file.FullName)
            Owner = ''; Routes = 0; Issues = $issues; LogHits = 0 }
        $rows.Add($row)
        try {
            $manifest = Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json
            if ([string]::IsNullOrWhiteSpace($manifest.toolId)) { throw 'Missing toolId.' }
            $row.Tool = $manifest.toolId
            $row.Owner = $manifest.ownerModuleId
            if ($manifest.type -eq 'dotnet-surface' -and !$manifest.routes.Count) { throw 'No routes declared.' }
            foreach ($route in $manifest.routes) {
                if ($manifest.type -eq 'dotnet-surface' -and $route.surface.kind -notin 'dotnet','web','declarative','headless','native') {
                    $issues.Add("Invalid surface kind for $($route.routeId).")
                }
                if ($route.surface.kind -ne 'dotnet') { continue }
                $row.Routes++
                try {
                    if (!$route.routeId -or [string]::IsNullOrWhiteSpace($route.surface.type)) { throw 'Missing routeId or factory type.' }
                    $dll = Resolve-PackageFile $file.DirectoryName $route.surface.assembly
                    if ([IO.Path]::GetExtension($dll) -ne '.dll') { throw "Expected a DLL at $dll." }
                    $null = [Reflection.AssemblyName]::GetAssemblyName($dll)
                } catch { $issues.Add("$($route.routeId) - $($_.Exception.Message)") }
            }
            if ($manifest.type -eq 'dotnet-surface' -and !$row.Routes) { $issues.Add('No dotnet route declared.') }
            $surfaceDir = if ($file.Directory.Name -eq 'ui') { Join-Path $file.DirectoryName 'surface' }
                          else { Join-Path $file.DirectoryName 'ui/surface' }
            if (Test-Path -LiteralPath $surfaceDir -PathType Container) {
                foreach ($dll in Get-ChildItem -LiteralPath $surfaceDir -Recurse -File) {
                    if ($dll.Name -in 'Avalonia.Controls.dll', 'MyPowerTools.AvaloniaSdk.dll') {
                        $issues.Add("Host assembly copy at $([IO.Path]::GetRelativePath($modules, $dll.FullName))")
                    }
                }
            }
        } catch { $issues.Add($_.Exception.Message) }
    }
    foreach ($file in Get-ChildItem -LiteralPath $modules -Filter module.json -Recurse -File) {
        $module = Get-Content -LiteralPath $file.FullName -Raw | ConvertFrom-Json
        foreach ($relative in $module.tools) { $null = Resolve-PackageFile $file.DirectoryName $relative }
    }
} catch { $sharedIssues.Add("Tool inventory - $($_.Exception.Message)") }

if ($hosts.Runner) {
    try {
        $since = $hosts.Runner.StartTime.ToUniversalTime()
        $logs = @(Get-ChildItem -LiteralPath $LogRoot -Filter '*.jsonl' -File | Where-Object LastWriteTimeUtc -ge $since)
        if (!$logs.Count) { throw "No current-session JSONL logs in $LogRoot." }
        $signature = "quarantined|System\.Runtime, Version=10\.0\.0\.0|Method 'CreateSurface'"
        foreach ($file in $logs) {
            $lineNumber = 0
            foreach ($line in [IO.File]::ReadLines($file.FullName)) {
                $lineNumber++
                if (!$line.Trim()) { continue }
                try {
                    $record = $line | ConvertFrom-Json
                    if (!$record.Time) { throw 'Missing Time.' }
                    if (([datetimeoffset]$record.Time).UtcDateTime -lt $since) { continue }
                    # Serialize the decoded record so escaped apostrophes in exception messages match.
                    if (($record | ConvertTo-Json -Depth 64 -Compress) -notmatch $signature) { continue }
                    $hit = "$($file.Name) line $lineNumber ($($Matches[0]))"
                    $affected = @($rows | Where-Object { $_.Tool -eq $record.ToolId -or
                        $_.Tool -eq $record.ModuleId -or ($_.Owner -and $_.Owner -eq $record.ModuleId) })
                    if (!$affected.Count) { $sharedIssues.Add($hit) }
                    foreach ($row in $affected) {
                        if (!$row.LogHits) { $row.Issues.Add($hit) }
                        $row.LogHits++
                    }
                } catch { throw "$($file.Name) line $lineNumber - $($_.Exception.Message)" }
            }
        }
    } catch { $sharedIssues.Add("Logs - $($_.Exception.Message)") }
} else { $sharedIssues.Add('Logs - Runner start time unavailable.') }
foreach ($process in $hosts.Values) {
    if ($process.HasExited) { $sharedIssues.Add("Host PID $($process.Id) exited during verification.") }
}

$scorecard = foreach ($row in $rows) {
    [pscustomobject]@{
        Tool = $row.Tool
        DotnetRoutes = $row.Routes
        LogHits = if ($hosts.Runner) { $row.LogHits } else { 'n/a' }
        Result = if ($row.Issues.Count -or $sharedIssues.Count) { 'FAIL' } else { 'PASS' }
        Findings = $row.Issues -join ', '
    }
}
$scorecard | Format-Table -AutoSize -Wrap | Out-Host
foreach ($issue in $sharedIssues) { Write-Host "FAIL (installation) $issue" }
if ($sharedIssues.Count -or @($scorecard | Where-Object Result -eq FAIL).Count) { exit 1 }
exit 0
