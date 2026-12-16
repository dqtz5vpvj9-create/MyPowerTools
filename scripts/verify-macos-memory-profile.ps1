[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$AppBundle,
    [ValidateSet('arm64', 'x64')][string]$Architecture = 'arm64'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $AppBundle 'Contents/MacOS')).ProviderPath
$dotnet = Join-Path (Split-Path -Parent $root) 'Resources/dotnet-runtime'
$files = @(Get-ChildItem -LiteralPath $root, $dotnet -File -Recurse)
$fxr = @($files | Where-Object Name -eq 'libhostfxr.dylib')
if ($fxr.Count -ne 1) { throw "Expected one hostfxr, found $($fxr.Count)." }
$version = $fxr[0].Directory.Name
if ($version -notmatch '^10\.\d+\.\d+$') { throw "Invalid private runtime version $version." }
$core = "shared/Microsoft.NETCore.App/$version"
$asp = "shared/Microsoft.AspNetCore.App/$version"
foreach ($name in @(
    "host/fxr/$version/libhostfxr.dylib", "$core/libcoreclr.dylib",
    "$core/libclrjit.dylib", "$core/libhostpolicy.dylib", "$core/System.Private.CoreLib.dll",
    "$core/Microsoft.NETCore.App.deps.json", "$core/Microsoft.NETCore.App.runtimeconfig.json",
    "$asp/Microsoft.AspNetCore.App.deps.json", "$asp/Microsoft.AspNetCore.App.runtimeconfig.json",
    "$asp/Microsoft.AspNetCore.Server.Kestrel.Core.dll"
)) {
    $path = Join-Path $dotnet $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "Missing private runtime asset $path." }
    $leaf = Split-Path -Leaf $path
    if (@($files | Where-Object Name -eq $leaf).Count -ne 1) { throw "Duplicate private runtime asset $leaf." }
}

$hosts = @(
    'MyPowerTools',
    'Cli/MyPowerTools.Cli',
    'Helpers/MyPowerTools Shell.app/Contents/MacOS/MyPowerTools.Shell.Avalonia',
    'Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner',
    'Helpers/MyPowerTools ServiceManager.app/Contents/MacOS/MyPowerTools.ServiceManager',
    'Helpers/MyPowerTools Remote Notifications.app/Contents/MacOS/RemoteNotifications.Service',
    "modules/android-tools-suite/macos/$Architecture/MPTAndroidTools.Runtime",
    'Services/adb-forwarder/AdbForwarder.Service',
    'Services/doubao-computer-use/DoubaoAgent.Controller.Service',
    'Services/screenease/ScreenEase.Service'
)
foreach ($hostPath in $hosts) {
    $path = Join-Path $root $hostPath
    $config = Get-Content -LiteralPath "$path.runtimeconfig.json" -Raw | ConvertFrom-Json -AsHashtable
    $options = $config.runtimeOptions
    $properties = $options.configProperties
    if ($options.includedFrameworks -or -not ($options.framework -or $options.frameworks) -or
        $options.rollForward -ne 'LatestMajor' -or
        $properties['System.GC.Server'] -ne $false -or $properties['System.GC.RetainVM'] -ne $false -or
        $properties['System.GC.ConserveMemory'] -ne 9 -or
        $properties['MyPowerTools.MacExtremeMemory'] -ne $true) {
        throw "Invalid Extreme memory profile on $hostPath."
    }
    if ($hostPath.EndsWith('/MyPowerTools.Runner') -and
        $properties['MyPowerTools.OwnerPipeExecutable'] -ne 'MPTAndroidTools.Runtime') {
        throw 'Missing owner pipe configuration on Runner.'
    }
    # The .NET apphost stores a search-location byte, a reserved byte, then a
    # NUL-terminated relative path. 0x02 selects exclusively AppRelative.
    $relative = [IO.Path]::GetRelativePath((Split-Path -Parent $path), $dotnet).Replace('\', '/')
    $hostBytes = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($path))
    $stamp = [string][char]2 + [char]0 + $relative + [char]0
    if (-not $hostBytes.Contains($stamp, [StringComparison]::Ordinal)) {
        throw "Unexpected runtime search path on $hostPath. Expected $relative."
    }
}
$owned = Join-Path $root "modules/android-tools-suite/macos/$Architecture/MPTAndroidTools.Runtime.dll"
if (-not [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($owned)).Contains('OwnedSidecar')) {
    throw 'Owned process lifetime support was not compiled into the bundled sidecar.'
}
$mib = [Math]::Round(($files | Measure-Object Length -Sum).Sum / 1MB, 2)
Write-Host "Verified $($hosts.Count) apphosts using one private .NET $version runtime. App code and private runtime = $mib MiB."
