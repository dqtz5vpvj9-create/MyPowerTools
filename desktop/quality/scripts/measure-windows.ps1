#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][int]$DesktopSession,
    [Parameter(Mandatory)][string]$OutputFile,
    [ValidateRange(5,3600)][int]$Seconds=30
)
$ErrorActionPreference='Stop'
$root = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs\MyPowerTools')) + '\'
function Get-InstalledProcessSet {
    $procs = @(Get-CimInstance Win32_Process -Filter "SessionId=$DesktopSession" -Property Name,ProcessId,ParentProcessId,ExecutablePath,CommandLine,SessionId)
    $found = @{}
    foreach ($p in $procs) {
        if ($p.ExecutablePath -like "$root*" -or
            ($p.Name -eq 'dotnet.exe' -and $p.CommandLine -like "*$root*") -or
            (-not $p.ExecutablePath -and $p.Name -in 'MyPowerTools.InputRemapHost.exe','MyPowerTools.Broker.exe','mpt-remap.exe','mpt-broker.exe')) {
            $found[[int]$p.ProcessId] = $p
        }
    }
    do {
        $n = $found.Count
        foreach ($p in $procs) {
            if ($p.Name -in 'conhost.exe','msedgewebview2.exe' -and $found.ContainsKey([int]$p.ParentProcessId)) {
                $found[[int]$p.ProcessId] = $p
            }
        }
    } while ($n -ne $found.Count)
    foreach ($p in $found.Values) {
        $group = switch -Regex ($p.Name) {
            '^MyPowerTools(\.Shell\.Avalonia)?\.exe$' {'shell';break}
            '^msedgewebview2\.exe$' {'webview';break}
            '^conhost\.exe$' {'console';break}
            'Remap|broker' {'helper';break}
            default {'backend'}
        }
        [pscustomobject]@{id=[int]$p.ProcessId;name=$p.Name;group=$group;hasPath=[bool]$p.ExecutablePath}
    }
}
$set = @(Get-InstalledProcessSet | Sort-Object id)
if (!$set.Count) {throw 'No installed MyPowerTools processes in this desktop session'}
$watch = [Diagnostics.Stopwatch]::StartNew()
$rows = @(for ($i=0;$i -le $Seconds;$i++) {
    $wait = $i*1000-$watch.ElapsedMilliseconds
    if ($wait -gt 0) {Start-Sleep -Milliseconds $wait}
    foreach($proc in $set) {
        $p = Get-Process -Id $proc.id -ErrorAction SilentlyContinue
        if (!$p -or ($p.ProcessName+'.exe') -ne $proc.name -or $p.SessionId -ne $DesktopSession) { continue }
        [pscustomobject]@{idx=$i;elapsedMs=$watch.ElapsedMilliseconds;id=$p.Id;privateBytes=$p.PrivateMemorySize64;
            workingSet=$p.WorkingSet64;cpuSeconds=$p.TotalProcessorTime.TotalSeconds}
    }
})
$end = @(Get-InstalledProcessSet | Sort-Object id)
$stable = $rows.Count -eq ($Seconds+1)*$set.Count -and ($set.id -join ',') -eq ($end.id -join ',')
$summary = @(foreach ($group in @('total')+@($set.group | Sort-Object -Unique)) {
    $ids = @($set | Where-Object {$group -eq 'total' -or $_.group -eq $group} | Select-Object -ExpandProperty id)
    $data = @($rows | Where-Object id -in $ids)
    $med = @($data | Group-Object idx | ForEach-Object {($_.Group|Measure-Object privateBytes -Sum).Sum} | Sort-Object)
    $cpu = ($data|Where-Object idx -eq $Seconds|Measure-Object cpuSeconds -Sum).Sum - ($data|Where-Object idx -eq 0|Measure-Object cpuSeconds -Sum).Sum
    [pscustomobject]@{group=$group;processes=$ids.Count;medianPrivateMiB=[Math]::Round($med[[int][Math]::Floor($med.Count/2)]/1MB,2);
        averagePrivateMiB=[Math]::Round(($data|Measure-Object privateBytes -Sum).Sum/($Seconds+1)/1MB,2);
        cpuSeconds=[Math]::Round($cpu,4);cpuPercent=[math]::Round($cpu/[Environment]::ProcessorCount/($watch.Elapsed.TotalSeconds)*100,4)}
})
[pscustomobject]@{endedUtc=[DateTime]::UtcNow;session=$DesktopSession;seconds=$Seconds;logicalProcessors=[Environment]::ProcessorCount;
    stable=$stable;processes=$set;finalProcesses=$end;summary=$summary;samples=$rows} | ConvertTo-Json -Depth 5 |
    Set-Content -LiteralPath $OutputFile -Encoding utf8NoBOM
$summary | Format-Table
if (!$stable) {Write-Warning 'Process set changed during measurement. Repeat after stabilization.'}
