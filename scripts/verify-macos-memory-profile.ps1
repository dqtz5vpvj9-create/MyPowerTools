[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$AppBundle,
    [ValidateSet('arm64', 'x64')][string]$Architecture = 'arm64',
    [switch]$RequireNativeRunner,
    [Alias('RequireNativeManager')][switch]$RequireNativeHelpers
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
$nativeCount = 0
foreach ($hostPath in $hosts) {
    $path = Join-Path $root $hostPath
    $nativeHelper = (Split-Path -Leaf $hostPath) -in @('MyPowerTools.ServiceManager', 'MPTAndroidTools.Runtime', 'RemoteNotifications.Service')
    $runner = $hostPath.EndsWith('/MyPowerTools.Runner')
    if (($nativeHelper -and $RequireNativeHelpers) -or ($runner -and $RequireNativeRunner) -or
        (($nativeHelper -or $runner) -and $IsMacOS -and -not (Test-Path -LiteralPath "$path.runtimeconfig.json"))) {
        if (-not $IsMacOS -or (Test-Path -LiteralPath "$path.runtimeconfig.json") -or
            (Test-Path -LiteralPath "$path.dll") -or (Get-Item -LiteralPath $path).Length -lt 1MB) {
            throw "Missing NativeAOT host at $path."
        }
        $expected = if ($Architecture -eq 'arm64') { 'arm64' } else { 'x86_64' }
        $slices = & /usr/bin/lipo -archs $path
        if ($LASTEXITCODE -ne 0 -or $slices -ne $expected) { throw "Expected a native $expected executable at $path." }
        $libraries = & /usr/bin/otool -L $path
        if ($LASTEXITCODE -ne 0 -or ($libraries | Select-Object -Skip 1 | Where-Object { $_ -match '^\s+/(?!usr/lib/|System/Library/)' })) {
            throw "$hostPath must load only system libraries, with no dependency on a local SDK or Homebrew."
        }
        $nativeCount++
        continue
    }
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
    if ($hostPath.EndsWith('/MyPowerTools.Runner')) {
        if ($properties['MyPowerTools.OwnerPipeExecutable'] -ne 'MPTAndroidTools.Runtime') {
            throw 'Missing owner pipe configuration on Runner.'
        }
        if ($properties['System.Runtime.TieredCompilation'] -isnot [bool] -or
            $properties['System.Runtime.TieredCompilation']) {
            throw 'Extreme Runner must use single-tier compilation.'
        }
    }
    if ((Split-Path -Leaf $path) -in @('MyPowerTools.Runner', 'RemoteNotifications.Service', 'MPTAndroidTools.Runtime')) {
        $managed = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes("$path.dll"))
        if (-not $managed.Contains('MacBackgroundMemory')) { throw "Missing startup trim in $hostPath." }
        if (-not $hostPath.EndsWith('/MPTAndroidTools.Runtime') -and $managed.Contains('OwnedSidecar')) {
            throw "Unexpected ownership pipe in $hostPath."
        }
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
if ((Test-Path -LiteralPath $owned) -and
    -not [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($owned)).Contains('OwnedSidecar')) {
    throw 'Owned process lifetime support was not compiled into the bundled sidecar.'
}
$mib = [Math]::Round(($files | Measure-Object Length -Sum).Sum / 1MB, 2)
Write-Host "Verified $($hosts.Count - $nativeCount) apphosts sharing .NET $version and $nativeCount NativeAOT helpers. Total = $mib MiB."
