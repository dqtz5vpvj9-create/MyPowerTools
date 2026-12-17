# Shared by the base bundle and the CLI added by publish-macos.ps1.
# Keep apphosts as the actual executables. A shell wrapper would lose the nested
# NSBundle identity and would not work for launchd, Finder and notification clicks.
function Install-MacPrivateRuntime {
    param(
        [Parameter(Mandatory)][string]$Stage,
        [Parameter(Mandatory)][string]$MacRoot,
        [Parameter(Mandatory)][string]$Rid
    )

    $project = Join-Path $PSScriptRoot '../packaging/macos/PrivateRuntime.csproj'
    $obj = Join-Path $Stage 'obj'
    New-Item -ItemType Directory -Path $Stage -Force | Out-Null
    & dotnet msbuild $project -nologo -restore -target:StagePrivateRuntime "-p:RuntimeIdentifier=$Rid" `
        "-p:BaseIntermediateOutputPath=$obj/" "-p:RuntimeStage=$Stage"
    if ($LASTEXITCODE -ne 0) { throw "Could not resolve the $Rid private runtime." }
    # In Contents/MacOS codesign interprets Microsoft.NETCore.App and
    # Microsoft.AspNetCore.App as nested application bundles. Keep the runtime
    # tree in Resources and sign its native libraries before sealing the app.
    $destination = Join-Path (Split-Path -Parent $MacRoot) 'Resources/dotnet-runtime'
    $packs = @{}
    foreach ($line in Get-Content -LiteralPath (Join-Path $Stage 'packs.txt')) {
        $framework, $version, $package = $line.Split('|', 3)
        if ($framework -notin @('Microsoft.NETCore.App', 'Microsoft.AspNetCore.App')) { continue }
        if ($packs.ContainsKey($framework) -or $version -notmatch '^10\.\d+\.\d+$') {
            throw "Invalid private runtime pack $framework $version."
        }
        $packs[$framework] = $version
        $assets = Join-Path $package "runtimes/$Rid"
        $shared = Join-Path $destination "shared/$framework/$version"
        New-Item -ItemType Directory -Force -Path $shared | Out-Null
        Get-ChildItem -LiteralPath (Join-Path $assets 'lib/net10.0') -File |
            Copy-Item -Destination $shared -Force
        if ($framework -eq 'Microsoft.NETCore.App') {
            $fxr = Join-Path $destination "host/fxr/$version"
            New-Item -ItemType Directory -Force -Path $fxr | Out-Null
            foreach ($file in Get-ChildItem -LiteralPath (Join-Path $assets 'native') -File) {
                $target = if ($file.Name -eq 'libhostfxr.dylib') { $fxr } else { $shared }
                Copy-Item -LiteralPath $file.FullName -Destination $target -Force
            }
        }
        foreach ($name in @("$framework.deps.json", "$framework.runtimeconfig.json")) {
            if (-not (Test-Path -LiteralPath (Join-Path $shared $name) -PathType Leaf)) {
                throw "Missing private framework file $name."
            }
        }
    }
    if ($packs.Count -ne 2 -or $packs['Microsoft.NETCore.App'] -ne $packs['Microsoft.AspNetCore.App']) {
        throw 'The private runtime requires matching .NET and ASP.NET Core packs.'
    }
    Write-Host "Staged one private .NET and ASP.NET Core runtime ($($packs['Microsoft.NETCore.App']), $Rid)."
}

function Get-MacPublishArguments {
    param(
        [Parameter(Mandatory)][string]$Mode,
        [Parameter(Mandatory)][string]$Stage,
        [Parameter(Mandatory)][string]$MacRoot,
        [Parameter(Mandatory)][string]$ExecutableDirectory
    )
    if ($Mode -eq 'Standard') { return @('--self-contained', 'true') }
    $template = Join-Path $Stage 'apphost'
    if (-not (Test-Path -LiteralPath $template -PathType Leaf)) { throw 'Missing private apphost template.' }
    $runtime = Join-Path (Split-Path -Parent $MacRoot) 'Resources/dotnet-runtime'
    $relative = [IO.Path]::GetRelativePath($ExecutableDirectory, $runtime).Replace('\', '/')
    # Existing projects still target net8.0. Only the SDK 9+ apphost supports AppRelative.
    # No environment or global fallback, including when the user has a newer SDK installed.
    return @(
        '--self-contained', 'false',
        '-p:UseAppHost=true', '-p:PublishSingleFile=false',
        "-p:AppHostSourcePath=$template", '-p:AppHostDotNetSearch=AppRelative',
        "-p:AppHostRelativeDotNet=$relative", '-p:RollForward=LatestMajor',
        '-p:ServerGarbageCollection=false', '-p:RetainVMGarbageCollection=false'
    )
}

function Set-MacMemoryProfile {
    param([Parameter(Mandatory)][string]$Directory, [Parameter(Mandatory)][string]$Mode)
    if ($Mode -eq 'Standard') { return }
    $configs = @(Get-ChildItem -LiteralPath $Directory -File -Filter '*.runtimeconfig.json')
    if ($configs.Count -eq 0) { throw "Missing host runtime configuration in $Directory." }
    foreach ($file in $configs) {
        $json = Get-Content -Raw -LiteralPath $file.FullName | ConvertFrom-Json -AsHashtable
        $options = $json.runtimeOptions
        if ($options.includedFrameworks -or -not ($options.framework -or $options.frameworks)) {
            throw "Expected a framework-dependent host in $($file.FullName)."
        }
        $options.configProperties ??= [ordered]@{}
        $options.configProperties['System.GC.Server'] = $false
        $options.configProperties['System.GC.RetainVM'] = $false
        $options.configProperties['System.GC.ConserveMemory'] = 9
        $options.configProperties['MyPowerTools.MacExtremeMemory'] = $true
        if ($file.Name -eq 'MyPowerTools.Runner.runtimeconfig.json') {
            # The long-lived Runner otherwise retains profiling data and multiple
            # code versions. Keep the startup/throughput trade-off local to this host.
            $options.configProperties['System.Runtime.TieredCompilation'] = $false
            $options.configProperties['MyPowerTools.OwnerPipeExecutable'] = 'MPTAndroidTools.Runtime'
        }
        $json | ConvertTo-Json -Depth 30 | Set-Content -LiteralPath $file.FullName -Encoding utf8
    }
}
