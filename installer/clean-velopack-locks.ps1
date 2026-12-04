[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$TargetRoot,
    [string]$ReportPath = ''
)

$ErrorActionPreference = 'SilentlyContinue'
$targetFull = [IO.Path]::GetFullPath($TargetRoot).TrimEnd('\', '/')
$targetPrefix = $targetFull + '\'

function Invoke-HiddenExe {
    param([string]$FilePath, [string]$Arguments)
    try {
        $psi = [Diagnostics.ProcessStartInfo]::new()
        $psi.FileName = $FilePath
        $psi.Arguments = $Arguments
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $p = [Diagnostics.Process]::Start($psi)
        if ($null -ne $p) {
            [void]$p.WaitForExit(5000)
            $p.Dispose()
        }
    }
    catch {}
}

function Get-SelfAndAncestors {
    $ids = [Collections.Generic.HashSet[int]]::new()
    [void]$ids.Add($PID)
    try {
        $map = @{}
        foreach ($proc in Get-CimInstance Win32_Process -ErrorAction SilentlyContinue) {
            $map[[int]$proc.ProcessId] = [int]$proc.ParentProcessId
        }
        $cur = $PID
        for ($depth = 0; $depth -lt 12; $depth++) {
            if ($map.ContainsKey($cur)) {
                $parent = $map[$cur]
                if ($parent -le 0 -or -not $ids.Add($parent)) { break }
                $cur = $parent
            }
            else {
                break
            }
        }
    }
    catch {}
    return $ids
}

$protectedPids = Get-SelfAndAncestors

function Stop-ProcessIdsForce {
    param([int[]]$Pids)
    $valid = @($Pids | Where-Object { $_ -gt 4 -and -not $protectedPids.Contains($_) } | Select-Object -Unique)
    if ($valid.Count -eq 0) { return }
    $argsList = '/F /T ' + (($valid | ForEach-Object { "/PID $_" }) -join ' ')
    Invoke-HiddenExe -FilePath "$env:SystemRoot\System32\taskkill.exe" -Arguments $argsList
    foreach ($id in $valid) {
        try {
            $p = Get-Process -Id $id -ErrorAction SilentlyContinue
            if ($null -ne $p) {
                $p.Kill()
                [void]$p.WaitForExit(1500)
                $p.Dispose()
            }
        }
        catch {}
    }
}

function Stop-ProcessesReferencingTarget {
    $hits = [Collections.Generic.List[int]]::new()
    $escaped = [Regex]::Escape($targetFull)
    try {
        foreach ($proc in Get-CimInstance Win32_Process -ErrorAction SilentlyContinue) {
            $procId = [int]$proc.ProcessId
            if ($protectedPids.Contains($procId)) { continue }
            $exe = [string]$proc.ExecutablePath
            $cmd = [string]$proc.CommandLine
            $name = [string]$proc.Name
            if ($name -ieq 'explorer.exe') { continue }
            if (($exe -and $exe.StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase)) -or
                ($cmd -and $cmd -match $escaped)) {
                $hits.Add($procId)
            }
        }
    }
    catch {}

    # Fallback via .NET Process.MainModule in case WMI/CIM is degraded.
    foreach ($p in Get-Process -ErrorAction SilentlyContinue) {
        try {
            if ($protectedPids.Contains($p.Id) -or $p.ProcessName -ieq 'explorer') { continue }
            $path = $p.MainModule.FileName
            if ($path -and $path.StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                $hits.Add($p.Id)
            }
        }
        catch {}
    }

    Stop-ProcessIdsForce -Pids $hits.ToArray()
}

# Windows Restart Manager (rstrtmgr.dll) identifies ANY process holding an open file handle
# to files inside TargetRoot — even if its ExecutablePath and CommandLine are outside TargetRoot.
Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public static class MptRestartManagerHelper
{
    private const int RmRebootReasonNone = 0;
    private const int CCH_RM_MAX_APP_NAME = 255;
    private const int CCH_RM_MAX_SVC_NAME = 63;

    [StructLayout(LayoutKind.Sequential)]
    private struct RM_UNIQUE_PROCESS
    {
        public int dwProcessId;
        public System.Runtime.InteropServices.ComTypes.FILETIME ProcessStartTime;
    }

    private enum RM_APP_TYPE
    {
        RmUnknownApp = 0,
        RmMainWindow = 1,
        RmOtherWindow = 2,
        RmService = 3,
        RmExplorer = 4,
        RmConsole = 5,
        RmCritical = 1000
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct RM_PROCESS_INFO
    {
        public RM_UNIQUE_PROCESS Process;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = CCH_RM_MAX_APP_NAME + 1)]
        public string strAppName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = CCH_RM_MAX_SVC_NAME + 1)]
        public string strServiceShortName;
        public RM_APP_TYPE ApplicationType;
        public uint AppStatus;
        public uint TSSessionId;
        [MarshalAs(UnmanagedType.Bool)]
        public bool bRestartable;
    }

    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    private static extern int RmStartSession(out uint pSessionHandle, int dwSessionFlags, string strSessionKey);

    [DllImport("rstrtmgr.dll")]
    private static extern int RmEndSession(uint pSessionHandle);

    [DllImport("rstrtmgr.dll", CharSet = CharSet.Unicode)]
    private static extern int RmRegisterResources(uint pSessionHandle, uint nFiles, string[] rgsFilenames,
        uint nApplications, [In] RM_UNIQUE_PROCESS[] rgApplications, uint nServices, string[] rgsServiceNames);

    [DllImport("rstrtmgr.dll")]
    private static extern int RmGetList(uint dwSessionHandle, out uint pnProcInfoNeeded, ref uint pnProcInfo,
        [In, Out] RM_PROCESS_INFO[] rgAffectedApps, ref uint lpdwRebootReasons);

    public sealed class LockerInfo
    {
        public int Pid;
        public string AppName;
        public bool IsCriticalOrExplorer;
    }

    public static LockerInfo[] GetLockingProcesses(string[] files)
    {
        var results = new List<LockerInfo>();
        if (files == null || files.Length == 0) return results.ToArray();

        uint handle;
        var key = Guid.NewGuid().ToString("N");
        if (RmStartSession(out handle, 0, key) != 0) return results.ToArray();
        try
        {
            const int batchSize = 200;
            var seen = new HashSet<int>();
            for (int offset = 0; offset < files.Length; offset += batchSize)
            {
                int count = Math.Min(batchSize, files.Length - offset);
                var slice = new string[count];
                Array.Copy(files, offset, slice, 0, count);
                if (RmRegisterResources(handle, (uint)slice.Length, slice, 0, null, 0, null) != 0)
                    continue;

                uint needed = 0, fetched = 0, reason = RmRebootReasonNone;
                int res = RmGetList(handle, out needed, ref fetched, null, ref reason);
                if (res == 234 && needed > 0) // ERROR_MORE_DATA
                {
                    var infos = new RM_PROCESS_INFO[needed];
                    fetched = needed;
                    res = RmGetList(handle, out needed, ref fetched, infos, ref reason);
                    if (res == 0)
                    {
                        for (int i = 0; i < fetched; i++)
                        {
                            int pid = infos[i].Process.dwProcessId;
                            if (seen.Add(pid))
                            {
                                results.Add(new LockerInfo
                                {
                                    Pid = pid,
                                    AppName = infos[i].strAppName ?? "",
                                    IsCriticalOrExplorer = infos[i].ApplicationType == RM_APP_TYPE.RmExplorer ||
                                                           infos[i].ApplicationType == RM_APP_TYPE.RmCritical
                                });
                            }
                        }
                    }
                }
            }
        }
        finally
        {
            RmEndSession(handle);
        }

        return results.ToArray();
    }
}
"@ -ErrorAction SilentlyContinue

function Stop-KernelFileLockers {
    param([string]$DirectoryPath)
    if (-not (Test-Path -LiteralPath $DirectoryPath -PathType Container)) { return @() }
    $files = @(Get-ChildItem -LiteralPath $DirectoryPath -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -in @('.exe', '.dll', '.ps1', '.cmd', '.bat', '.json', '.log', '.db', '.sqlite', '.nupkg') } |
        Select-Object -ExpandProperty FullName)
    if ($files.Count -eq 0) { return @() }
    $lockers = @([MptRestartManagerHelper]::GetLockingProcesses($files))
    $killIds = @($lockers | Where-Object { -not $_.IsCriticalOrExplorer -and -not $protectedPids.Contains($_.Pid) } | Select-Object -ExpandProperty Pid)
    if ($killIds.Count -gt 0) {
        Stop-ProcessIdsForce -Pids $killIds
    }
    return $lockers
}

# Phase 1: Stop scheduled remapper task and supervisor processes FIRST so nothing respawns children.
Invoke-HiddenExe -FilePath "$env:SystemRoot\System32\schtasks.exe" -Arguments '/End /TN "\MyPowerTools WinSpace Shift"'
Invoke-HiddenExe -FilePath "$env:SystemRoot\System32\taskkill.exe" -Arguments '/F /T /IM "MyPowerTools.ServiceManager.exe" /IM "MyPowerTools.Runner.exe"'
Start-Sleep -Milliseconds 250

# Phase 2: Stop UI hosts, known service units, and out-of-proc tool runtimes.
Invoke-HiddenExe -FilePath "$env:SystemRoot\System32\taskkill.exe" -Arguments '/F /T /IM "MyPowerTools.Shell.Avalonia.exe" /IM "MyPowerTools.WebToolHost.exe" /IM "MyPowerTools.exe" /IM "ScreenEase.Service.exe" /IM "AdbForwarder.Service.exe" /IM "RemoteNotifications.Service.exe" /IM "DoubaoAgent.Controller.Service.exe" /IM "Xbrd.CodexQuota.Service.exe" /IM "Xbrd.Mem.Service.exe" /IM "MPTAndroidTools.Runtime.exe" /IM "AudioRelay.Runtime.exe" /IM "ImeManager.Runtime.exe" /IM "LocalLagCleaner.Runtime.exe" /IM "NssmManager.Runtime.exe"'

if (-not (Test-Path -LiteralPath $targetFull -PathType Container)) {
    exit 0
}

# Phase 3 + 4: Repeatedly sweep by ExecutablePath, CommandLine, AND Windows Restart Manager handles,
# then verify TargetRoot\current (and TargetRoot) can actually be cleared cleanly before Velopack runs.
$lastLockers = @()
for ($attempt = 1; $attempt -le 5; $attempt++) {
    Stop-ProcessesReferencingTarget
    $lastLockers = Stop-KernelFileLockers -DirectoryPath $targetFull
    Start-Sleep -Milliseconds 350

    $currentDir = Join-Path $targetFull 'current'
    if (Test-Path -LiteralPath $currentDir -PathType Container) {
        try {
            Remove-Item -LiteralPath $currentDir -Recurse -Force -ErrorAction Stop
        }
        catch {
            # Some handle is still open; retry loop will identify and kill it.
        }
    }

    if (-not (Test-Path -LiteralPath $currentDir -PathType Container)) {
        # Try removing the whole target root too (leaving nothing for Velopack Setup to fail on).
        try {
            Remove-Item -LiteralPath $targetFull -Recurse -Force -ErrorAction Stop
        }
        catch {
            # Check for locks in root (e.g., Update.exe or Velopack.log).
        }
    }

    if (-not (Test-Path -LiteralPath $targetFull -PathType Container)) {
        exit 0
    }
}

# Fallback: if a transient/AV FILE_SHARE_DELETE handle prevented immediate Delete,
# moving TargetRoot aside clears the exact path for Velopack Setup and schedules RunOnce cleanup.
$staleTarget = "$targetFull.stale.$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())"
try {
    Move-Item -LiteralPath $targetFull -Destination $staleTarget -Force -ErrorAction Stop
    try {
        $runOnceKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\RunOnce'
        if (-not (Test-Path -LiteralPath $runOnceKey)) { New-Item -Path $runOnceKey -Force | Out-Null }
        Set-ItemProperty -LiteralPath $runOnceKey -Name "MptCleanupStale_$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())" `
            -Value "`"$env:SystemRoot\System32\cmd.exe`" /d /c rd /s /q `"$staleTarget`""
    }
    catch {}
    exit 0
}
catch {
    # Truly locked (non-share-delete handle, elevated process, or active CWD) — report exact culprit below.
}

# If TargetRoot still exists after 5 sweeps and rename fallback, report the EXACT locking processes/files so we never fail blindly.
$remainingFiles = @(Get-ChildItem -LiteralPath $targetFull -Recurse -File -ErrorAction SilentlyContinue | Select-Object -First 10 -ExpandProperty FullName)
$finalLockers = Stop-KernelFileLockers -DirectoryPath $targetFull
$reportLines = [Collections.Generic.List[string]]::new()
$reportLines.Add("以下进程或文件仍占用安装目录 $targetFull ：")
if ($finalLockers.Count -gt 0) {
    foreach ($l in $finalLockers) {
        $procObj = Get-Process -Id $l.Pid -ErrorAction SilentlyContinue
        $pName = if ($procObj) { $procObj.ProcessName } else { $l.AppName }
        $reportLines.Add("  - 进程：$pName (PID $($l.Pid)) [$($l.AppName)]")
    }
}
else {
    $reportLines.Add("  - 未检出普通用户态占用进程（可能是管理员权限进程、资源管理器窗口或杀毒软件短暂占用）")
}
if ($remainingFiles.Count -gt 0) {
    $reportLines.Add("未删除的残留文件（前 $($remainingFiles.Count) 个）：")
    foreach ($rf in $remainingFiles) {
        $reportLines.Add("  - $rf")
    }
}
if (-not [string]::IsNullOrWhiteSpace($ReportPath)) {
    $reportLines | Set-Content -LiteralPath $ReportPath -Encoding UTF8
}
exit 42
