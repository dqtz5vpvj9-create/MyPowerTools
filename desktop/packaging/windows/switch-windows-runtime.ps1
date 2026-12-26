#Requires -Version 7.0
# Called only by the verified desktop installer in the interactive session.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][psobject]$SyncedSource,
    [string]$Staged,
    [switch]$RepairComponents,
    [switch]$Rollback
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$parent = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs'))
$live = Join-Path $parent 'MyPowerTools'
$data = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'MyPowerTools'))
$store = Join-Path $parent 'MyPowerTools.native-staging'
$recovery = Join-Path $env:LOCALAPPDATA 'MyPowerToolsRecovery'
$journal = Join-Path $recovery 'active.json'
$session = (Get-Process -Id $PID).SessionId
if (-not $IsWindows -or $session -eq 0 -or
    $MyInvocation.ScriptName -ne (Join-Path $PSScriptRoot 'start-windows-dev-rust.ps1') -or
    $SyncedSource.Commit -notmatch '^[a-f0-9]{40}$') {
    throw 'Start via scripts/Start-MyPowerTools-Dev.ps1 -Rust only.'
}
function Assert-LocalEntry {
    param([string]$Path)
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "Linked path: $Path" }
    if ($item.FullName -ne [IO.Path]::GetFullPath($Path)) { throw 'Unexpected resolved installation path' }
}
foreach ($path in @($parent, $live, $data, $store)) { Assert-LocalEntry $path }
[void][IO.Directory]::CreateDirectory($recovery)
Assert-LocalEntry $recovery
function Assert-InstallPath([string]$Path) {
    $absolute = [IO.Path]::GetFullPath($Path)
    if ($absolute -ne $Path) { throw 'Noncanonical installation path' }
    $folder = [IO.Path]::GetDirectoryName($absolute)
    $leaf = [IO.Path]::GetFileName($absolute)
    if ($absolute -ne $live -and
        -not ($folder -eq $parent -and $leaf -match '^MyPowerTools\.(previous|retired)-[a-f0-9]{32}$') -and
        -not ($folder -eq $store -and $leaf -match '^app-[a-f0-9]{12}-release$')) {
        throw "Installation move outside designated paths: $absolute"
    }
    Assert-LocalEntry $folder
    if (Test-Path -LiteralPath $absolute) { Assert-LocalEntry $absolute }
}
function Move-InstallTree([string]$Source, [string]$Destination) {
    Assert-InstallPath $Source
    Assert-InstallPath $Destination
    if ($Source -ne $live -and $Destination -ne $live) { throw 'Expected a live install endpoint' }
    if ($Destination -ne $live -and (Test-Path -LiteralPath $Destination)) { throw 'Destination must be absent' }
    # A shell, a terminal or a file watcher may hold the installation root.
    # Keep that root and the MCP token in place. Transfer only product entries.
    [void][IO.Directory]::CreateDirectory($Destination)
    Assert-LocalEntry $Destination
    $movedItems = [Collections.Generic.List[string]]::new()
    $items = @('MyPowerTools.exe','mpt.exe','mpt-core.exe','mpt-transfer-mcp.exe','mpt-remap.exe',
        'mpt-web.exe','mpt-updater.exe','mpt-broker.exe','mpt-capture.exe','mpt-maintenance.exe',
        'mpt-maintenance.pkg','Cli','TransferMcpCLI',
        'TransferMcp\Server','build-provenance.json','dev-update.manifest.json')
    # Shared interpreter assets belong to the installation, not a particular
    # build. Keep their absolute paths stable, including during rollback.
    if (!(Test-IsNative $Source)) {
        $items += @('ServiceManager','Runner','Shell','InputRemap','Broker','service-units','modules')
        $items += @(Get-ChildItem -LiteralPath $Source -Directory -Filter 'Shell.bak-*' | Select-Object -ExpandProperty Name)
    }
    function Move-Component([string]$From, [string]$To, [string]$Name) {
        $src = [IO.Path]::GetFullPath((Join-Path $From $Name))
        $dst = [IO.Path]::GetFullPath((Join-Path $To $Name))
        if (!$src.StartsWith($From+'\') -or !$dst.StartsWith($To+'\')) { throw 'Component path escaped installation' }
        Assert-LocalEntry ([IO.Path]::GetDirectoryName($src))
        Assert-LocalEntry $src
        $folder = [IO.Path]::GetDirectoryName($dst)
        [void][IO.Directory]::CreateDirectory($folder)
        Assert-LocalEntry $folder
        if (Test-Path -LiteralPath $dst) { throw "Component already present: $Name" }
        if ([IO.Directory]::Exists($src)) { [IO.Directory]::Move($src,$dst) }
        else { [IO.File]::Move($src,$dst) }
    }
    try {
        foreach ($name in $items) {
            if (!(Test-Path -LiteralPath (Join-Path $Source $name))) {continue}
            try { Move-Component $Source $Destination $name }
            catch {
                if ($Source -eq $live -and $name -in 'modules','Broker','InputRemap','service-units') {
                    Write-Warning "Inactive support directory held open: $name"
                    continue
                }
                throw
            }
            $movedItems.Add($name)
        }
    } catch {
        $movedItems.Reverse()
        foreach ($name in $movedItems) {Move-Component $Destination $Source $name}
        throw
    }
}
function Get-OwnedProcess([string]$Base) {
    Get-Process | Where-Object {
        $_.SessionId -eq $session -and $_.Path -and $_.Path.StartsWith($Base+'\',[StringComparison]::OrdinalIgnoreCase)
    }
}
function Invoke-MaintenanceCheck([string]$Base, [string]$Mode) {
    Assert-InstallPath $Base
    if ($Mode -notin '--ensure','--status','--update') { throw 'Invalid maintenance request' }
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = Join-Path $Base 'mpt-maintenance.exe'
    Assert-LocalEntry $psi.FileName
    $psi.WorkingDirectory = $Base
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = $psi.StandardErrorEncoding = [Text.Encoding]::UTF8
    $psi.ArgumentList.Add($Mode)
    $check = [Diagnostics.Process]::Start($psi)
    try {
        $out = $check.StandardOutput.ReadToEndAsync()
        $err = $check.StandardError.ReadToEndAsync()
        $check.WaitForExit()
        if ($check.ExitCode -ne 0) {
            throw "Windows maintenance failed $($check.ExitCode) $($err.GetAwaiter().GetResult())"
        }
        if ($Mode -eq '--status') {
            $record = $out.GetAwaiter().GetResult() | ConvertFrom-Json
            if (!$record.enrolled -or $record.sequence -lt 1) { throw 'Windows maintenance health check failed' }
            Write-Host "Protected component verified, sequence $($record.sequence)."
        }
    } finally { $check.Dispose() }
}
function Test-RemapEnabled {
    $config = Join-Path $data 'state\tools\ime-manager\win-space-shift.json'
    if (!(Test-Path -LiteralPath $config)) { return $false }
    Assert-LocalEntry $config
    $item = Get-Content -Raw -LiteralPath $config | ConvertFrom-Json -AsHashtable
    return $item['enabled'] -is [bool] -and $item['enabled']
}
function Restore-Companions([bool]$Transfer) {
    $supervised = Test-Path -LiteralPath (Join-Path $live 'mpt-maintenance.exe')
    $expected = @()
    if ($Transfer -and (Test-Path -LiteralPath (Join-Path $live 'TransferMcp\http.token'))) {
        $unit = Join-Path $data 'ServiceManager\units\mpt-transfer-mcp.service.json'
        if (Test-Path -LiteralPath $unit) {
            $spec = Get-Content -Raw -LiteralPath $unit | ConvertFrom-Json -AsHashtable
            if (!$supervised -or !$spec.autostart) {
                if (!(Get-OwnedProcess $live | Where-Object ProcessName -eq 'mpt-transfer-mcp')) {
                    $null = Start-Installed 'mpt-transfer-mcp.exe'
                }
            }
            $expected += 'mpt-transfer-mcp'
        }
    }
    if (Test-RemapEnabled) {
        if (!$supervised -and !(Get-OwnedProcess $live | Where-Object ProcessName -eq 'mpt-remap')) {
            $null = Start-Installed 'mpt-remap.exe' @('--data-root',$data)
        }
        $expected += 'mpt-remap'
    }
    if (!$expected.Count) { return }
    $limit = [DateTime]::UtcNow.AddSeconds(18)
    do {
        $running = @(Get-OwnedProcess $live | Select-Object -ExpandProperty ProcessName)
        $bad = @($expected | Where-Object { $key = $_; @($running | Where-Object {$_ -eq $key}).Count -ne 1 })
        if (!$bad.Count) { Write-Host "Restored $($expected -join ',')"; return }
        Start-Sleep -Milliseconds 300
    } while ([DateTime]::UtcNow -lt $limit)
    throw "Companion health failed: $($bad -join ',')"
}
function Start-Installed([string]$Relative,[string[]]$Arguments=@(),[switch]$Wait) {
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = Join-Path $live $Relative
    Assert-LocalEntry $psi.FileName
    $psi.WorkingDirectory = $live
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = [bool]$Wait
    $psi.Environment['MPT_DATA_ROOT'] = $data
    if ($Relative -eq 'mpt-transfer-mcp.exe') {
        $psi.Environment['MPT_MCP_TOKEN_FILE'] = Join-Path $live 'TransferMcp\http.token'
        $unitConfig = Get-Content -LiteralPath (Join-Path $data 'ServiceManager\units\mpt-transfer-mcp.service.json') -Raw | ConvertFrom-Json
        $psi.Environment['MPT_MCP_PORT'] = [string]$unitConfig.environment.MPT_MCP_PORT
        $psi.CreateNoWindow = $true
    }
    foreach ($key in 'MPT_RUST_DEV','MPT_SHELL_PIPE','MPT_HOSTCONTROL_ENDPOINT','MPT_ENDPOINT_ADDRESS','MPT_SERVICEMANAGER_ENDPOINT','MPT_DEV_HEADLESS_CORE') {
        [void]$psi.Environment.Remove($key)
    }
    foreach ($arg in $Arguments) { $psi.ArgumentList.Add($arg) }
    $process = [Diagnostics.Process]::Start($psi)
    if (!$Wait) { return $process }
    if (!$process.WaitForExit(20000)) { throw "Shutdown request timed out: $Relative" }
    if ($process.ExitCode -ne 0) { Write-Warning "$Relative exited $($process.ExitCode)" }
    $process.Dispose()
}
function Stop-Installed([bool]$Native) {
    $old = @(Get-OwnedProcess $live)
    $names = @($old | Select-Object -ExpandProperty ProcessName)
    if ($Native) {
        foreach ($p in $old) {
            if ($p.Path -eq (Join-Path $live 'MyPowerTools.exe')) {
                [void]$p.CloseMainWindow()
                [void]$p.WaitForExit(5000)
            }
        }
        if ('mpt-core' -in $names) { Start-Installed 'mpt.exe' @('service','shutdown','--data-root',$data) -Wait }
        # The current core reaps its own children. Older releases started
        # the MCP bridge outside the supervisor. Reap only those exact images.
        foreach ($p in $old) {
            if (!$p.HasExited -and $p.Path -in @((Join-Path $live 'mpt-transfer-mcp.exe'),(Join-Path $live 'mpt-remap.exe'))) {
                if (!$p.WaitForExit(3500)) {
                    $p.Kill()
                    [void]$p.WaitForExit(5000)
                }
            }
        }
    } else {
        $shell = 'Shell\MyPowerTools.Shell.Avalonia.exe'
        $cli = 'Cli\MyPowerTools.Cli.exe'
        if ('MyPowerTools.Shell.Avalonia' -in $names) { Start-Installed $shell @('--shutdown-shell') -Wait }
        if ('MyPowerTools.ServiceManager' -in $names) {
            if (Test-Path -LiteralPath (Join-Path $data 'ServiceManager\units\mpt-runner.service.json')) {
                Start-Installed $cli @('service','stop','mpt-runner.service') -Wait
            }
            Start-Installed $cli @('service','shutdown') -Wait
        }
        if (Get-OwnedProcess $live | Where-Object ProcessName -eq 'MyPowerTools.Runner') {
            Start-Installed $shell @('--smoke','--timeout-ms','5000','--quit-runner','--modules',(Join-Path $live 'modules'),'--data-root',$data) -Wait
        }
    }
    $end = [DateTime]::UtcNow.AddSeconds(6)
    do {
        $left = @(Get-OwnedProcess $live)
        if (!$left.Count) { return }
        Start-Sleep -Milliseconds 350
    } while ([DateTime]::UtcNow -lt $end)
    if (!$Native) {
        # The legacy service manager can acknowledge shutdown and keep
        # supervising its children. Follow the Dev updater's bounded fallback.
        # Process identity and its exact per-user path must both match.
        foreach ($relative in @(
            'ServiceManager\MyPowerTools.ServiceManager.exe',
            'TransferMcp\Server\MyPowerTools.TransferMcp.exe',
            'service-units\doubao-agent.controller.service\bin\DoubaoAgent.Controller.Service.exe',
            'service-units\xbrd.codex-quota.service\bin\Xbrd.CodexQuota.Service.exe',
            'service-units\xbrd.mem.service\bin\Xbrd.Mem.Service.exe',
            'service-units\ddns.service\bin\Ddns.Service.exe',
            'service-units\adb-forwarder.service\bin\AdbForwarder.Service.exe',
            'service-units\remote-notifications.service\bin\RemoteNotifications.Service.exe',
            'service-units\screenease.service\bin\ScreenEase.Service.exe',
            'modules\android-tools-suite\windows\x64\MPTAndroidTools.Runtime.exe'
        )) {
            $expectedPath = Join-Path $live $relative
            foreach ($p in $old) {
                if ($p.HasExited -or $p.Path -ne $expectedPath) { continue }
                $current = Get-Process -Id $p.Id -ErrorAction SilentlyContinue
                if ($current -and $current.SessionId -eq $session -and $current.Path -eq $expectedPath -and
                    $current.StartTime -eq $p.StartTime -and !$p.HasExited) {
                    try { $p.Kill(); [void]$p.WaitForExit(5000) }
                    catch { if (!$p.HasExited) { throw } }
                }
            }
        }
    }
    $left = @(Get-OwnedProcess $live)
    if ($left.Count) { throw "Waiting for active components: $($left.ProcessName -join ', ')" }
}
function Get-LaunchInfo {
    $run = Get-Item -LiteralPath 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
    $manager = $run.GetValue('MyPowerTools.ServiceManager')
    $runner = $run.GetValue('MyPowerTools.Runner')
    if ($manager -and -not $manager.StartsWith(('"' + $live + '\ServiceManager\MyPowerTools.ServiceManager.exe"'),[StringComparison]::OrdinalIgnoreCase)) {
        throw 'ServiceManager autostart is owned by a different installation'
    }
    if ($runner -and $runner -ne ('"' + $live + '\mpt-core.exe"') -and
        -not $runner.StartsWith(('"' + $live + '\Runner\MyPowerTools.Runner.exe"'),[StringComparison]::OrdinalIgnoreCase)) {
        throw 'Runner autostart is owned by a different installation'
    }
    [ordered]@{manager=$manager;runner=$runner}
}
function Set-LaunchInfo($Info) {
    $null = Get-LaunchInfo
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Software\Microsoft\Windows\CurrentVersion\Run',$true)
    try {
        foreach ($row in 'manager','runner') {
            $name = if ($row -eq 'manager') {'MyPowerTools.ServiceManager'} else {'MyPowerTools.Runner'}
            if ($Info[$row]) { $key.SetValue($name,[string]$Info[$row]) } else { $key.DeleteValue($name,$false) }
        }
    } finally { $key.Dispose() }
}
function Backup-Profile([string]$To) {
    # Store only small configuration/state files alongside the user's profile.
    # No WebView profiles, executable packages, caches, or IPC tokens.
    $dirs = @('settings','state','RemoteNotifications','ddns')
    foreach ($sub in 'state\tools','state\modules') {
        $dir = Join-Path $data $sub
        if (Test-Path -LiteralPath $dir) {
            Assert-LocalEntry $dir
            foreach ($child in Get-ChildItem -LiteralPath $dir -Directory) {
                if (!($child.Attributes -band [IO.FileAttributes]::ReparsePoint)) { $dirs += Join-Path $sub $child.Name }
            }
        }
    }
    foreach ($rel in $dirs) {
        $dir = Join-Path $data $rel
        if (!(Test-Path -LiteralPath $dir)) { continue }
        Assert-LocalEntry $dir
        foreach ($f in Get-ChildItem -LiteralPath $dir -File) {
            if ($f.Extension -notin '.json','.pb','.toml' -or $f.Length -gt 16MB -or ($f.Attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
            $target = Join-Path $To $rel
            [void][IO.Directory]::CreateDirectory($target)
            [IO.File]::Copy($f.FullName,(Join-Path $target $f.Name))
        }
    }
}
function Read-NativeUnits {
    $probe = [Diagnostics.ProcessStartInfo]::new()
    $probe.FileName = Join-Path $live 'mpt.exe'
    $probe.UseShellExecute = $false
    $probe.CreateNoWindow = $true
    $probe.RedirectStandardOutput = $true
    $probe.StandardOutputEncoding = [Text.Encoding]::UTF8
    foreach ($arg in @('service','list','--data-root',$data,'--json')) { $probe.ArgumentList.Add($arg) }
    $reader = [Diagnostics.Process]::Start($probe)
    try {
        $read = $reader.StandardOutput.ReadToEndAsync()
        if (!$reader.WaitForExit(5000)) { $reader.Kill(); return }
        $raw = $read.GetAwaiter().GetResult()
        if ($reader.ExitCode -eq 0 -and $raw) { $raw | ConvertFrom-Json }
    } finally { $reader.Dispose() }
}
function Get-HealthyUnits($Services) {
    $Services | Where-Object {
        $_.running -and $_.state -eq 'Active' -and $_.generation -gt 0 -and !$_.lastError
    } | Select-Object -ExpandProperty unitId
}
function Start-Checked([bool]$Native, [string[]]$Units=@()) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    if (!$Native -and !(Get-OwnedProcess $live | Where-Object ProcessName -eq 'MyPowerTools.ServiceManager')) {
        $null = Start-Installed 'ServiceManager\MyPowerTools.ServiceManager.exe' @('--headless','--data-root',$data)
    }
    $p = Start-Installed 'MyPowerTools.exe' @('--data-root',$data)
    $firstWindow = $null
    $requested = @{}
    do {
        $w = if ($Native) { 'MyPowerTools' } else { 'MyPowerTools.Shell.Avalonia' }
        $b = if ($Native) { 'mpt-core' } else { 'MyPowerTools.Runner' }
        $shell = Get-Process -Name $w -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $session -and $_.Path -like "$live\*" -and $_.MainWindowHandle } | Select-Object -First 1
        if ($shell -and $null -eq $firstWindow) { $firstWindow = $timer.ElapsedMilliseconds }
        $core = Get-Process -Name $b -ErrorAction SilentlyContinue | Where-Object { $_.SessionId -eq $session -and $_.Path -like "$live\*" } | Select-Object -First 1
        if ($shell -and $core) {
            if (!$Native) { Write-Host "Restored desktop $($shell.Id) runner $($core.Id)"; return }
            $services = @(Read-NativeUnits)
            if ($services.Count) {
                $running = @(Get-HealthyUnits $services)
                $missing = @($Units | Where-Object {$_ -notin $running})
                foreach ($service in $services) {
                    $id = $service.unitId
                    if ($id -in $missing -and !$service.autostart -and !$service.running -and
                        $id -match '^[a-z0-9.-]+\.service$' -and !$requested.ContainsKey($id)) {
                        $requested[$id] = $true
                        Start-Installed 'mpt.exe' @('service','start',$id,'--data-root',$data,'--json') -Wait
                    }
                }
                if (!$missing.Count -and $shell.Responding) {
                    Write-Host "Desktop ready session $session window $($shell.Id) core $($core.Id) firstWindowMs $firstWindow readyMs $($timer.ElapsedMilliseconds) active $($running -join ',')"
                    return
                }
            }
        }
        if ($Native -and $p.HasExited -and $p.ExitCode -ne 0) { throw "Desktop startup failed with code $($p.ExitCode)" }
        Start-Sleep -Milliseconds 250
    } while ($timer.Elapsed.TotalSeconds -lt 40)
    throw "Readiness failed. Check startup diagnostics under $data\logs."
}
function Get-LegacyOta {
    try {
        $scheduler = New-Object -ComObject Schedule.Service
        $scheduler.Connect()
        $task = $scheduler.GetFolder('\').GetTask('MyPowerTools OTA Check')
        if ($task.Definition.Actions.Item(1).Arguments -like ('*"' + $live + '\ota-update.ps1" -Command Check*')) { return $task }
    } catch { return $null }
}
function Save-Receipt([string]$File,$Value) {
    $tmp = $File+'.'+[guid]::NewGuid().ToString('N')
    [IO.File]::WriteAllText($tmp,($Value | ConvertTo-Json -Depth 8))
    [IO.File]::Move($tmp,$File,$true)
}
function Get-StartLinks {
    $folder = Join-Path ([Environment]::GetFolderPath('Programs')) 'MyPowerTools'
    if (!(Test-Path -LiteralPath $folder)) {return}
    Assert-LocalEntry $folder
    $ws = New-Object -ComObject WScript.Shell
    foreach ($link in Get-ChildItem -LiteralPath $folder -File -Filter 'MyPowerTools*.lnk') {
        Assert-LocalEntry $link.FullName
        $item = $ws.CreateShortcut($link.FullName)
        if ($item.Arguments -like '*\MyPowerTools\scripts\Start-MyPowerTools-Dev.ps1*' -and $item.TargetPath -like '*\pwsh.exe') { $item }
    }
}
function Restore-Links([string]$From) {
    $folder = Join-Path ([Environment]::GetFolderPath('Programs')) 'MyPowerTools'
    if (!(Test-Path -LiteralPath $folder)) {return}
    Assert-LocalEntry $folder
    Assert-LocalEntry $From
    foreach ($link in Get-ChildItem -LiteralPath $From -File -Filter 'MyPowerTools*.lnk') {
        Assert-LocalEntry $link.FullName
        $target = Join-Path $folder $link.Name
        if (Test-Path -LiteralPath $target) {Assert-LocalEntry $target}
        [IO.File]::Copy($link.FullName,$target,$true)
    }
}
function Set-InitialUnits([string[]]$Active) {
    $path = Join-Path $data 'settings\desktop.settings.json'
    if (Test-Path -LiteralPath $path) { return }
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $path))
    Assert-LocalEntry (Split-Path -Parent $path)
    $startup = [ordered]@{}
    foreach ($unit in 'adb-forwarder.service','remote-notifications.service','screenease.service','doubao-agent.controller.service','xbrd.mem.service','xbrd.codex-quota.service','ddns.service','input-monitor.service','remote-tool-gateway.service','file-transfer.service') {
        $startup[$unit] = ($unit -in $Active)
    }
    $doc = [ordered]@{ModuleId='desktop';Revision=1;ValuesJson=(@{autostart=$startup}|ConvertTo-Json -Compress);UpdatedAt=[DateTime]::UtcNow.ToString('o')}
    $tmp = $path+'.'+[guid]::NewGuid().ToString('N')
    [IO.File]::WriteAllText($tmp,($doc|ConvertTo-Json -Compress))
    [IO.File]::Move($tmp,$path)
}
function Test-IsNative([string]$Directory) {
    return [IO.File]::Exists((Join-Path $Directory 'mpt-core.exe')) -and [IO.File]::Exists((Join-Path $Directory 'mpt.exe'))
}
function Test-CurrentRelease {
    param($Expected)
    # A repeated install of the same working build should not interrupt an
    # open window, file transfer or active service. Never trust a receipt
    # alone. Verify the exact staged program hashes and compatibility paths.
    $path = Join-Path $live 'dev-update.manifest.json'
    if (![IO.File]::Exists($path)) { return $false }
    Assert-LocalEntry $path
    $actual = Get-Content -Raw -LiteralPath $path | ConvertFrom-Json -AsHashtable
    if ($actual['sourceCommit'] -cne $Expected.sourceCommit -or
        $actual['configuration'] -ne 'Release' -or $actual['appSubdir'] -ne '.' -or
        $actual['dataRoot'] -ne $data -or $actual['runtime'] -ne 'rust-native') { return $false }
    $spec = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'layout-spec.json') | ConvertFrom-Json
    $hashes = @{}
    foreach ($name in $spec.rootExecutables) { $hashes[$name] = $Expected.files[$name] }
    $hashes['Cli\MyPowerTools.Cli.exe'] = $hashes['mpt.exe']
    $hashes['TransferMcpCLI\MyPowerTools.Cli.exe'] = $hashes['mpt.exe']
    $hashes['TransferMcp\Server\MyPowerTools.TransferMcp.exe'] = $hashes['mpt-transfer-mcp.exe']
    foreach ($name in $hashes.Keys) {
        if (!$actual['files'] -or $actual.files[$name] -ne $hashes[$name]) { return $false }
        $file = $live
        foreach ($component in $name.Split('\')) {
            $file = Join-Path $file $component
            if (!(Test-Path -LiteralPath $file)) { return $false }
            Assert-LocalEntry $file
        }
        if (![IO.File]::Exists($file) -or (Get-FileHash -LiteralPath $file).Hash -ne $hashes[$name]) { return $false }
    }
    $running = @(Get-OwnedProcess $live)
    $apps = @('MyPowerTools.exe','mpt-core.exe')
    if (Test-RemapEnabled) { $apps += 'mpt-remap.exe' }
    $unit = Join-Path $data 'ServiceManager\units\mpt-transfer-mcp.service.json'
    if ([IO.File]::Exists($unit) -and [IO.File]::Exists((Join-Path $live 'TransferMcp\http.token'))) {
        Assert-LocalEntry $unit
        if ((Get-Content -Raw -LiteralPath $unit | ConvertFrom-Json -AsHashtable)['autostart']) {
            $apps += 'mpt-transfer-mcp.exe'
        }
    }
    foreach ($appName in $apps) {
        $exe = Join-Path $live $appName
        if (@($running | Where-Object Path -eq $exe).Count -ne 1) { return $false }
    }
    $units = @(Read-NativeUnits)
    return ($units.Count -gt 0 -and @($units | Where-Object { $_.running -and $_.lastError }).Count -eq 0)
}
function Test-RuntimeLayout([string]$Directory) {
    Assert-LocalEntry $Directory
    $required = @('Python312\python.exe','Doubao\.venv\Scripts\python.exe',
        'Doubao\.venv\Scripts\mcp-server.exe','Doubao\tool_server\main.py','Doubao\tool_server\config.toml',
        'Doubao\mcp_server\src\mcp_server\main.py','Doubao\planner\src\planner\app.py',
        'Doubao\planner\config.toml','SmartBird\py_modules\logging_lib.py')
    foreach ($file in $required) {
        $item = $Directory
        foreach ($segment in $file.Split('\')) {
            $item = Join-Path $item $segment
            Assert-LocalEntry $item
        }
        if (![IO.File]::Exists($item) -or (Get-Item -LiteralPath $item).Length -lt 1) {
            throw "Incomplete runtime asset $file"
        }
    }
}
function Restore-SharedRuntime($Record) {
    $destination = Join-Path $live 'Runtimes'
    if (Test-Path -LiteralPath $destination) {
        Test-RuntimeLayout $destination
        Write-Host 'Shared runtime already present and verified.'
        return
    }
    $seen = @{}
    while ($Record) {
        $key = $Record.key
        if ($key -cnotmatch '^[a-f0-9]{32}$' -or $seen.ContainsKey($key)) { throw 'Invalid recovery chain' }
        $seen[$key] = $true
        $backup = Join-Path $parent ('MyPowerTools.previous-' + $key)
        Assert-InstallPath $backup
        $source = Join-Path $backup 'Runtimes'
        if (Test-Path -LiteralPath $source) {
            $saved = Join-Path $recovery $key
            Assert-LocalEntry $saved
            $proof = Join-Path $saved 'transaction.json'
            Assert-LocalEntry $proof
            $receipt = Get-Content -Raw -LiteralPath $proof | ConvertFrom-Json -AsHashtable
            if ($receipt.key -cne $key -or $receipt.sourceCommit -cne $Record.sourceCommit) {
                throw 'Runtime origin does not match the recovery record'
            }
            Test-RuntimeLayout $source
            foreach ($item in Get-ChildItem -LiteralPath $source -Force) {
                if ($item.Name -notin 'Doubao','Python312','SmartBird','README.dev-placeholder.txt') {
                    throw 'Unexpected shared runtime entry'
                }
                Assert-LocalEntry $item.FullName
            }
            # Same-volume rename is atomic, refuses replacement, and restores
            # the shared location used by the original version on rollback.
            [IO.Directory]::Move($source,$destination)
            try { Test-RuntimeLayout $destination } catch {
                [IO.Directory]::Move($destination,$source)
                throw
            }
            Write-Host "Verified shared runtime recovered from $key."
            return
        }
        $Record = $Record.prior
    }
    throw 'Could not locate the recorded runtime assets'
}
$lease = [IO.File]::Open((Join-Path $recovery 'install.lock'),'OpenOrCreate','ReadWrite','None')
try {
    $previous = $null
    if (Test-Path -LiteralPath $journal) {
        Assert-LocalEntry $journal
        $previous = Get-Content -Raw -LiteralPath $journal | ConvertFrom-Json -AsHashtable
    }
    $native = Test-IsNative $live
    if ($RepairComponents) {
        if (!$native -or !$previous -or $Rollback -or $Staged) { throw 'Expected a live native installation' }
        Restore-SharedRuntime $previous
        & (Join-Path $PSScriptRoot 'prepare-native-tools.ps1') -AppRoot $live -RepoRoot $SyncedSource.RepositoryRoot
        return
    }
    $ota = Get-LegacyOta
    if ($Rollback) {
        if (!$previous -or !$native -or $previous.key -notmatch '^[0-9a-f]{32}$') { throw 'No active Rust transaction to roll back.' }
        $old = Join-Path $parent ('MyPowerTools.previous-' + $previous.key)
        $saved = Join-Path $recovery $previous.key
        Assert-InstallPath $old
        Assert-LocalEntry (Join-Path $old 'MyPowerTools.exe')
        Assert-LocalEntry $saved
        $retired = Join-Path $parent ('MyPowerTools.retired-' + [guid]::NewGuid().ToString('N'))
        Stop-Installed $true
        Move-InstallTree $live $retired
        try { Move-InstallTree $old $live } catch {
            Move-InstallTree $retired $live
            Start-Checked $true
            throw
        }
        Set-LaunchInfo $previous.run
        Restore-Links $saved
        if ($previous.ota -and $ota) { $ota.Enabled = $true }
        if ($previous.prior) { Save-Receipt $journal $previous.prior }
        else { [IO.File]::Move($journal,(Join-Path $saved 'rolled-back.json')) }
        Start-Checked (Test-IsNative $live)
        return
    }
    $expected = Join-Path $store ('app-' + $SyncedSource.Commit.Substring(0,12) + '-release')
    if ($Staged -ne $expected) { throw 'Not a synchronized Release staging tree' }
    Assert-InstallPath $Staged
    $manifest = Join-Path $Staged 'dev-update.manifest.json'
    $receipt = Get-Content -Raw -LiteralPath $manifest | ConvertFrom-Json -AsHashtable
    if ($receipt.sourceCommit -ne $SyncedSource.Commit -or $receipt.dataRoot -ne $data -or $receipt.runtime -ne 'rust-native') {
        throw 'Receipt is not a native live Release'
    }
    $app = Join-Path $live 'MyPowerTools.exe'
    Assert-LocalEntry $app
    if (!$native) {
        Assert-LocalEntry (Join-Path $live 'Cli\MyPowerTools.Cli.exe')
        Assert-LocalEntry (Join-Path $live 'Shell\MyPowerTools.Shell.Avalonia.exe')
    }
    Restore-SharedRuntime $previous
    & (Join-Path $PSScriptRoot 'prepare-native-tools.ps1') -AppRoot $live -RepoRoot $SyncedSource.RepositoryRoot
    & (Join-Path $PSScriptRoot 'prepare-personal-audio.ps1') -RepoRoot $SyncedSource.RepositoryRoot
    # Complete enrollment before stopping any user processes. An existing
    # enrollment takes the query-only branch and can never trigger UAC.
    $previouslyEnrolled = [IO.File]::Exists((Join-Path $live 'mpt-maintenance.exe')) -or
        [IO.File]::Exists((Join-Path $env:ProgramFiles 'MyPowerTools\Maintenance\enrolled.json'))
    if ($previouslyEnrolled) { Invoke-MaintenanceCheck $Staged '--update' }
    else { Invoke-MaintenanceCheck $Staged '--ensure' }
    Invoke-MaintenanceCheck $Staged '--status'
    if ($native -and $previouslyEnrolled -and (Test-CurrentRelease $receipt)) {
        Write-Host "Release already active. Verified installed files and reused registration without restarting."
        return
    }
    $key = [guid]::NewGuid().ToString('N')
    $old = Join-Path $parent ('MyPowerTools.previous-' + $key)
    $saved = Join-Path $recovery $key
    [void][IO.Directory]::CreateDirectory($saved)
    Assert-LocalEntry $saved
    $run = Get-LaunchInfo
    $record = [ordered]@{key=$key;sourceCommit=$SyncedSource.Commit;sourceUpstream=$SyncedSource.Upstream;run=$run;ota=($null -ne $ota -and $ota.Enabled);prior=$previous}
    $links = @(Get-StartLinks)
    foreach ($link in $links) { [IO.File]::Copy($link.FullName,(Join-Path $saved ([IO.Path]::GetFileName($link.FullName)))) }
    $active = @()
    $wasMcp = @(Get-OwnedProcess $live | Where-Object ProcessName -in 'MyPowerTools.TransferMcp','mpt-transfer-mcp').Count -gt 0
    if ($native -and @(Get-OwnedProcess $live | Where-Object ProcessName -eq 'mpt-core').Count) {
        $services = @(Read-NativeUnits)
        if (!$services.Count) { throw 'Could not read the active services before updating' }
        $active = @(Get-HealthyUnits $services)
    }
    if (!$native) {
        foreach ($p in Get-OwnedProcess $live) {
            if ($p.ProcessName -in 'AdbForwarder.Service','RemoteNotifications.Service','ScreenEase.Service') {
                $unit = switch ($p.ProcessName) {
                    'AdbForwarder.Service' {'adb-forwarder.service'}
                    'RemoteNotifications.Service' {'remote-notifications.service'}
                    'ScreenEase.Service' {'screenease.service'}
                }
                $active += $unit
            }
        }
    }
    # Preserve the legacy CLI and MCP paths for existing local invocations.
    foreach ($alias in @(@('mpt.exe','Cli\MyPowerTools.Cli.exe'),@('mpt.exe','TransferMcpCLI\MyPowerTools.Cli.exe'),@('mpt-transfer-mcp.exe','TransferMcp\Server\MyPowerTools.TransferMcp.exe'))) {
        $dest = Join-Path $Staged $alias[1]
        $dir = [IO.Path]::GetDirectoryName($dest)
        [void][IO.Directory]::CreateDirectory($dir)
        Assert-LocalEntry $dir
        if (Test-Path -LiteralPath $dest) {Assert-LocalEntry $dest}
        [IO.File]::Copy((Join-Path $Staged $alias[0]),$dest,$true)
        $receipt.files[$alias[1]] = $receipt.files[$alias[0]]
    }
    $receipt.appSubdir = '.'
    Save-Receipt $manifest $receipt
    Save-Receipt (Join-Path $saved 'transaction.json') $record
    Backup-Profile (Join-Path $saved 'profile')
    $moved = $false
    $installed = $false
    $pausedOta = $false
    $hadSettings = Test-Path -LiteralPath (Join-Path $data 'settings\desktop.settings.json')
    try {
        if ($record.ota) {
            try { $ota.Enabled = $false; $pausedOta = $true }
            catch { Write-Warning 'The legacy OTA check could not be paused. Its script stays with the inactive installation.' }
        }
        Write-Host "Verified Release $($receipt.sourceCommit). Recovery $saved. Restoring units $($active -join ',')"
        Stop-Installed $native
        Move-InstallTree $live $old
        $moved = $true
        Move-InstallTree $Staged $live
        $installed = $true
        if (!$native) { Set-InitialUnits $active }
        Start-Checked $true $active
        Restore-Companions $wasMcp
        Invoke-MaintenanceCheck $live '--status'
        if ($run.manager -or $run.runner) { Set-LaunchInfo @{manager=$null;runner=('"'+$live+'\mpt-core.exe"')} }
        foreach ($link in $links) {
            $link.TargetPath = $app
            $link.WorkingDirectory = $live
            $link.Arguments = '--data-root "' + $data + '"'
            $link.IconLocation = $app + ',0'
            $link.WindowStyle = 1
            $link.Save()
        }
        $record.ota = $pausedOta
        Save-Receipt $journal $record
        Write-Host "Release activated. Prior installation $old"
    } catch {
        $failure = $_
        Write-Warning "Activation failed: $($failure.Exception.Message). Restoring installation."
        if ($installed) {
            Stop-Installed $true
            Move-InstallTree $live (Join-Path $parent ('MyPowerTools.retired-' + $key))
        }
        if ($moved) { Move-InstallTree $old $live }
        if (!$native -and !$hadSettings -and $installed) {
            $file = Join-Path $data 'settings\desktop.settings.json'
            if (Test-Path -LiteralPath $file) { [IO.File]::Move($file,(Join-Path $saved 'failed-desktop.settings.json')) }
        }
        Set-LaunchInfo $run
        Restore-Links $saved
        if ($pausedOta) { $ota.Enabled = $true }
        Start-Checked $native $active
        if ($native) { Restore-Companions $wasMcp }
        throw $failure
    }
} finally { $lease.Dispose() }
