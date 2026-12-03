<#
.SYNOPSIS
  Builds every first-party tool (runtime package + dotnet Surface project) and
  collects the outputs under artifacts/tools/<tool-id>/<version>/.

.DESCRIPTION
  This is the suite-level orchestrator. It:

    1. Builds the local SDK bundles (NuGet / npm / protocol / CLI) by delegating
       to scripts/build-sdk.ps1. The per-tool builds consume these contracts.
    2. For each tool, delegates the runtime (.MyPowerTools) build and module
       package staging to that tool's own build.ps1. Each tool's build.ps1 is
       authoritative for the runtime package because it knows the adapter
       project, the module template, the required MSBuild property
       (MyPowerToolsRepoRoot), and the post-build assembly assertion.
    3. For each tool, additionally builds + packs the tool's .Surface project
       (the dotnet-surface companion that defines the tool's UI surface) and
       drops the nupkg next to the runtime package.
    4. Collects the staged runtime package and the Surface nupkg into a clean,
       versioned directory: artifacts/tools/<tool-id>/<version>/
    5. Emits artifacts/tools/source-manifest.json with branch / short hash /
       dirty flag for both the superproject and each tool submodule, plus the
       list of artifacts produced per tool.

  The tool build.ps1 files live in git submodules, so this script does not edit
  them. It calls them with -MyPowerToolsRepoRoot and layers the Surface build on
  top, which is the cleanest contract split.

.PARAMETER Configuration
  Build configuration (Debug / Release). Defaults to Release.

.PARAMETER OutputRoot
  Where the collected artifacts land. Defaults to artifacts/tools under the
  repository root. Must stay under the repository's artifacts directory.

.PARAMETER Version
  Optional version override for every selected tool. When omitted, each tool's
  declared release version is used.

.PARAMETER SkipSdk
  Skip the SDK bundle build (use when artifacts/sdk is already up to date).

.PARAMETER MaxToolWorkers
  Maximum concurrent whole-tool runtime/Surface builds (1 or 2). Defaults to 2.
  Use 1 for the original serial build order. Collection and signing remain serial.

.PARAMETER ToolId
  Optional tool id. When supplied, only that tool is built. May be specified
  multiple times: -ToolId adb-forwarder -ToolId screenease.

.EXAMPLE
  pwsh scripts/build-all-tools.ps1
.EXAMPLE
  pwsh scripts/build-all-tools.ps1 -ToolId screenease -Configuration Debug
#>
[CmdletBinding()]
param(
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',

    [string]$OutputRoot = '',

    [string]$Version = '',

    [switch]$SkipSdk,

    [string[]]$ToolId = @(),

    [ValidateRange(1, 2)]
    [int]$MaxToolWorkers = 2
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# ---------------------------------------------------------------------------
# Paths
# ---------------------------------------------------------------------------
$repoRoot = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$artifactsRoot = [System.IO.Path]::GetFullPath((Join-Path $repoRoot 'artifacts'))

if ([string]::IsNullOrWhiteSpace($OutputRoot)) {
    $OutputRoot = Join-Path $artifactsRoot 'tools'
}
$OutputRoot = [System.IO.Path]::GetFullPath($OutputRoot)
$allowedPrefix = $artifactsRoot.TrimEnd(
        [System.IO.Path]::DirectorySeparatorChar,
        [System.IO.Path]::AltDirectorySeparatorChar) + [System.IO.Path]::DirectorySeparatorChar
if (-not $OutputRoot.StartsWith($allowedPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputRoot must stay under $artifactsRoot (got '$OutputRoot')."
}

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$ArgumentList,
        [string]$Activity
    )
    if ($Activity) { Write-Host "  > $Activity" -ForegroundColor DarkGray }
    & $FilePath @ArgumentList | Out-Host
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) {
        throw "$FilePath failed with exit code $exitCode."
    }
}

function Get-GitValue {
    param(
        [Parameter(Mandatory = $true)][string]$RepoPath,
        [Parameter(Mandatory = $true)][string[]]$GitArgs
    )
    try {
        $out = & git -C $RepoPath @GitArgs 2>$null
        if ($LASTEXITCODE -eq 0 -and $null -ne $out) {
            return ($out -join "`n").Trim()
        }
    } catch {
        # fall through to empty
    }
    return ''
}

function Get-SourceInfo {
    param([string]$Path)
    $branch = Get-GitValue -RepoPath $Path -GitArgs @('rev-parse', '--abbrev-ref', 'HEAD')
    $commit = Get-GitValue -RepoPath $Path -GitArgs @('rev-parse', '--short', 'HEAD')
    $porcelain = Get-GitValue -RepoPath $Path -GitArgs @('status', '--porcelain')
    return [ordered]@{
        branch = $branch
        commit = $commit
        dirty  = -not [string]::IsNullOrWhiteSpace($porcelain)
    }
}

function Copy-DirectoryContents {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        throw "Tool package source is missing: $Source"
    }
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    foreach ($item in Get-ChildItem -LiteralPath $Source -Force) {
        Copy-Item -LiteralPath $item.FullName -Destination $Destination -Recurse -Force
    }
}

function Copy-SurfaceOutput {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination,
        [Parameter(Mandatory = $true)][string]$AssemblyName
    )
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        throw "Surface output is missing: $Source"
    }
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    foreach ($extension in @('*.dll', '*.pdb', '*.deps.json')) {
        Get-ChildItem -LiteralPath $Source -File -Filter $extension |
            Copy-Item -Destination $Destination -Force
    }
    $expectedAssembly = Join-Path $Destination $AssemblyName
    if (-not (Test-Path -LiteralPath $expectedAssembly -PathType Leaf)) {
        throw "Surface assembly was not staged: $expectedAssembly"
    }
}

# Resolve the dotnet host once. tool build.ps1 scripts resolve it themselves,
# but the Surface pack step here uses the same one for consistency.
$dotnet = (Get-Command 'dotnet' -CommandType Application -ErrorAction Stop).Source

# ---------------------------------------------------------------------------
# Tool registry
#
# RuntimeStagePath is the directory the tool's build.ps1 writes its staged
# runtime package to. Every existing tool writes to artifacts/package under the
# tool root (remote-notifications writes one level deeper under
# android-tools-suite). These mirror scripts/build-tool-packages.ps1.
#
# Optional = $true reserves a slot for a tool whose sources have not landed in this
# checkout yet (for example an Android module still being implemented in
# tools/<tool>/android-integration). A full-suite build skips such an entry with a
# warning instead of failing; an explicit -ToolId request for a missing tool still
# fails, because silently building nothing is worse than a clear error.
# ---------------------------------------------------------------------------
# Using [pscustomobject] (not hashtable) so that property access is type-safe
# and ConvertTo-Json serializes values deterministically (hashtable iteration
# under strict mode can wrap single string values in one-element arrays).
$toolRegistry = @(
    [pscustomobject]@{
        Id               = 'remote-tool-gateway'
        Version          = '0.1.0'
        BuildScript      = 'tools\remote-tool-gateway\build.ps1'
        SurfaceProject   = 'tools\remote-tool-gateway\src\RemoteToolGateway.Surface\RemoteToolGateway.Surface.csproj'
        SurfaceAssembly  = 'RemoteToolGateway.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\remote-tool-gateway\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'file-transfer'
        Version          = '0.1.0'
        BuildScript      = 'tools\file-transfer\build.ps1'
        SurfaceProject   = 'tools\file-transfer\src\FileTransfer.Surface\FileTransfer.Surface.csproj'
        SurfaceAssembly  = 'FileTransfer.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\file-transfer\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'adb-forwarder'
        Version          = '0.2.0'
        BuildScript      = 'tools\adb-forwarder\build.ps1'
        SurfaceProject   = 'tools\adb-forwarder\current-integration\src\AdbForwarder.Surface\AdbForwarder.Surface.csproj'
        SurfaceAssembly  = 'AdbForwarder.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\adb-forwarder\artifacts\package'
        ServiceUnits     = @(
            [pscustomobject]@{
                Project = 'tools\adb-forwarder\current-integration\src\AdbForwarder.Service\AdbForwarder.Service.csproj'
                Manifest = 'tools\adb-forwarder\current-integration\src\AdbForwarder.Service\unit-manifest.json'
                UnitId   = 'adb-forwarder.service'
            }
        )
    },
    [pscustomobject]@{
        Id               = 'doubao-computer-use'
        Version          = '0.3.0'
        BuildScript      = 'tools\doubao-computer-use\build.ps1'
        SurfaceProject   = 'tools\doubao-computer-use\current-integration\src\DoubaoAgent.Surface\DoubaoAgent.Surface.csproj'
        SurfaceAssembly  = 'DoubaoAgent.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\doubao-computer-use\artifacts\package'
        ServiceUnits     = @(
            [pscustomobject]@{
                Project = 'tools\doubao-computer-use\current-integration\src\DoubaoAgent.Controller.Service\DoubaoAgent.Controller.Service.csproj'
                Manifest = 'tools\doubao-computer-use\current-integration\src\DoubaoAgent.Controller.Service\unit-manifest.json'
                UnitId   = 'doubao-agent.controller.service'
            }
        )
    },
    [pscustomobject]@{
        Id               = 'remote-notifications'
        Version          = '0.2.0'
        BuildScript      = 'tools\remote-notifications\build.ps1'
        SurfaceProject   = 'tools\remote-notifications\current-integration\src\RemoteNotifications.Surface\RemoteNotifications.Surface.csproj'
        SurfaceAssembly  = 'RemoteNotifications.Surface.dll'
        SurfaceTarget    = 'modules\notifications\ui\surface'
        RuntimeStagePath = 'tools\remote-notifications\artifacts\package\android-tools-suite'
        ServiceUnits     = @(
            [pscustomobject]@{
                Project = 'tools\remote-notifications\current-integration\src\RemoteNotifications.Service\RemoteNotifications.Service.csproj'
                Manifest = 'tools\remote-notifications\current-integration\src\RemoteNotifications.Service\unit-manifest.json'
                UnitId   = 'remote-notifications.service'
            }
        )
    },
    [pscustomobject]@{
        Id               = 'remote-commands'
        Version          = '0.2.0'
        BuildScript      = 'tools\remote-commands\build.ps1'
        SurfaceProject   = 'tools\remote-commands\current-integration\src\RemoteCommands.Surface\RemoteCommands.Surface.csproj'
        SurfaceAssembly  = 'RemoteCommands.Surface.dll'
        SurfaceTarget    = 'modules\remote-commands\ui\surface'
        RuntimeStagePath = 'tools\remote-notifications\artifacts\package\android-tools-suite'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'paste-image'
        Version          = '0.1.0'
        BuildScript      = 'tools\paste-image\build.ps1'
        SurfaceProject   = 'tools\paste-image\current-integration\src\PasteImage.Surface\PasteImage.Surface.csproj'
        SurfaceAssembly  = 'PasteImage.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\paste-image\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'screenshot'
        Version          = '0.1.0'
        BuildScript      = 'tools\screenshot\build.ps1'
        SurfaceProject   = 'tools\screenshot\current-integration\src\Screenshot.Surface\Screenshot.Surface.csproj'
        SurfaceAssembly  = 'Screenshot.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\screenshot\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'input-monitor'
        Version          = '0.1.0'
        BuildScript      = 'tools\input-monitor\build.ps1'
        SurfaceProject   = 'tools\input-monitor\current-integration\src\InputMonitor.Surface\InputMonitor.Surface.csproj'
        SurfaceAssembly  = 'InputMonitor.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\input-monitor\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'audio-relay'
        Version          = '0.1.0'
        BuildScript      = 'tools\audio-relay\build.ps1'
        SurfaceProject   = ''
        SurfaceAssembly  = ''
        SurfaceTarget    = ''
        RuntimeStagePath = 'tools\audio-relay\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'local-lag-cleaner'
        Version          = '0.3.0'
        BuildScript      = 'tools\local-lag-cleaner\build.ps1'
        SurfaceProject   = ''
        SurfaceAssembly  = ''
        SurfaceTarget    = ''
        RuntimeStagePath = 'tools\local-lag-cleaner\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'ime-manager'
        Version          = '0.1.0'
        BuildScript      = 'tools\ime-manager\build.ps1'
        SurfaceProject   = ''
        SurfaceAssembly  = ''
        SurfaceTarget    = ''
        RuntimeStagePath = 'tools\ime-manager\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'nssm-manager'
        Version          = '2.24.101'
        BuildScript      = 'tools\nssm-manager\build.ps1'
        SurfaceProject   = 'tools\nssm-manager\sdk-tool\src\NssmManager.Tool\NssmManager.Tool.csproj'
        SurfaceAssembly  = 'NssmManager.Tool.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\nssm-manager\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        Id               = 'screenease'
        Version          = '0.2.0'
        BuildScript      = 'tools\screenease\build.ps1'
        SurfaceProject   = 'tools\screenease\current-integration\src\ScreenEase.Surface\ScreenEase.Surface.csproj'
        SurfaceAssembly  = 'ScreenEase.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\screenease\artifacts\package'
        ServiceUnits     = @(
            [pscustomobject]@{
                Project = 'tools\screenease\current-integration\src\ScreenEase.Service\ScreenEase.Service.csproj'
                Manifest = 'tools\screenease\current-integration\src\ScreenEase.Service\unit-manifest.json'
                UnitId   = 'screenease.service'
            }
        )
    },
    [pscustomobject]@{
        Id               = 'smartbird-thermostat'
        Version          = '0.2.0'
        BuildScript      = 'tools\smartbird-thermostat\build.ps1'
        SurfaceProject   = 'tools\smartbird-thermostat\current-integration\src\SmartBird.Surface\SmartBird.Surface.csproj'
        SurfaceAssembly  = 'SmartBird.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\smartbird-thermostat\artifacts\package'
        ServiceUnits     = @()
    },
    [pscustomobject]@{
        # Remote XBRD panel + source health. The package is a pure HTTP-facade module
        # (module.json entrypoints: [{ kind = 'http', baseUrl = publisher }]) plus two
        # Service Units that publish quota.mem / quota.codex. No in-proc module assembly.
        Id               = 'xbrd'
        Version          = '0.1.0'
        BuildScript      = 'tools\xbrd\build.ps1'
        SurfaceProject   = 'tools\xbrd\current-integration\src\Xbrd.Surface\Xbrd.Surface.csproj'
        SurfaceAssembly  = 'Xbrd.Surface.dll'
        SurfaceTarget    = 'ui\surface'
        RuntimeStagePath = 'tools\xbrd\artifacts\package'
        ServiceUnits     = @(
            [pscustomobject]@{
                Project  = 'tools\xbrd\current-integration\src\Xbrd.Mem.Service\Xbrd.Mem.Service.csproj'
                Manifest = 'tools\xbrd\current-integration\src\Xbrd.Mem.Service\unit-manifest.json'
                UnitId   = 'xbrd.mem.service'
            },
            [pscustomobject]@{
                Project  = 'tools\xbrd\current-integration\src\Xbrd.CodexQuota.Service\Xbrd.CodexQuota.Service.csproj'
                Manifest = 'tools\xbrd\current-integration\src\Xbrd.CodexQuota.Service\unit-manifest.json'
                UnitId   = 'xbrd.codex-quota.service'
            }
        )
    }
)

if ($ToolId.Count -gt 0) {
    $wanted = New-Object 'System.Collections.Generic.HashSet[string]' ([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($id in $ToolId) { [void]$wanted.Add($id) }
    # Wrap in @(...) so a single match stays a 1-element array.
    $toolRegistry = @($toolRegistry | Where-Object { $wanted.Contains($_.Id) })
    $knownIds = @($toolRegistry | ForEach-Object { $_.Id })
    $missing = @($ToolId | Where-Object { $knownIds -notcontains $_ })
    if ($missing.Count -gt 0) {
        throw "Unknown -ToolId value(s): $($missing -join ', '). Known: $($knownIds -join ', ')"
    }
}
# An explicit selection is a request for that tool, so a not-yet-landed optional tool
# must fail loudly instead of being skipped like it is in a full-suite build.
$strictToolSelection = $ToolId.Count -gt 0

# ---------------------------------------------------------------------------
# Prepare output
# ---------------------------------------------------------------------------
if (Test-Path -LiteralPath $OutputRoot) {
    if ($ToolId.Count -eq 0) {
        # A full suite build produces a fresh, complete collection.
        Remove-Item -LiteralPath $OutputRoot -Recurse -Force
    } else {
        # A targeted developer build replaces only the selected tool outputs.
        foreach ($tool in $toolRegistry) {
            $selectedOutput = Join-Path $OutputRoot $tool.Id
            if (Test-Path -LiteralPath $selectedOutput) {
                Remove-Item -LiteralPath $selectedOutput -Recurse -Force
            }
        }
    }
}
New-Item -ItemType Directory -Path $OutputRoot -Force | Out-Null

# ---------------------------------------------------------------------------
# 1) SDK bundles
# ---------------------------------------------------------------------------
$pwshExecutable = if ($IsWindows) { 'pwsh.exe' } else { 'pwsh' }
$cliFileName = if ($IsWindows) { 'MyPowerTools.Cli.exe' } else { 'MyPowerTools.Cli' }

if (-not $SkipSdk) {
    Write-Host '==> Building SDK bundles (NuGet / npm / protocol / CLI)...' -ForegroundColor Cyan
    $sdkScript = Join-Path $repoRoot 'scripts\build-sdk.ps1'
    if (-not (Test-Path -LiteralPath $sdkScript -PathType Leaf)) {
        throw "SDK build script not found: $sdkScript"
    }
    Invoke-Native -FilePath $pwshExecutable -ArgumentList @(
        '-NoLogo', '-NoProfile', '-NonInteractive', '-File', $sdkScript,
        '-Configuration', $Configuration
    ) -Activity 'pwsh scripts/build-sdk.ps1'
} else {
    Write-Host '==> Skipping SDK bundles (-SkipSdk).' -ForegroundColor DarkGray
}

# The SDK CLI is already built above (or explicitly supplied by -SkipSdk's caller).
# Share this immutable executable with runtime builders instead of rebuilding its
# dependency graph for each validation/pack invocation.
$cliExe = Join-Path $repoRoot (Join-Path 'artifacts\sdk\cli' $cliFileName)
if (-not (Test-Path -LiteralPath $cliExe -PathType Leaf)) {
    throw "SDK CLI is missing: $cliExe"
}
$prebuiltCliTools = @('screenshot', 'input-monitor', 'local-lag-cleaner', 'ime-manager', 'nssm-manager')

# ---------------------------------------------------------------------------
# 2 + 3) Per-tool runtime build (delegated) + Surface build/pack
# ---------------------------------------------------------------------------
$perToolManifest = New-Object System.Collections.ArrayList
$toolBuildStates = New-Object System.Collections.ArrayList
$skippedOptionalTools = New-Object System.Collections.ArrayList

function Invoke-ToolBuild {
    param($Tool, $repoRoot, $Configuration, $Version, $dotnet, $cliExe, $prebuiltCliTools, $pwshExecutable, $strictToolSelection)

    $currentToolId    = [string]$tool.Id
    $toolBuildScript  = $tool.BuildScript
    $toolSurfaceProj  = $tool.SurfaceProject
    $toolRuntimeStage = $tool.RuntimeStagePath
    $toolVersion      = if ([string]::IsNullOrWhiteSpace($Version)) { $tool.Version } else { $Version }

    Write-Host ''
    Write-Host "==> [$currentToolId] runtime package via build.ps1" -ForegroundColor Cyan

    $buildScriptPath = Join-Path $repoRoot $toolBuildScript
    if (-not (Test-Path -LiteralPath $buildScriptPath -PathType Leaf)) {
        $isOptional = $tool.PSObject.Properties['Optional'] -and [bool]$tool.Optional
        if ($isOptional -and -not $strictToolSelection) {
            Write-Warning "[$currentToolId] optional tool has not landed in this checkout; skipping $toolBuildScript."
            return $null
        }
        throw "Tool build script missing: $buildScriptPath"
    }
    $runtimeBuildArguments = @(
        '-NoLogo', '-NoProfile', '-NonInteractive', '-File', $buildScriptPath,
        '-MyPowerToolsRepoRoot', $repoRoot
    )
    if ($currentToolId -in $prebuiltCliTools) {
        $runtimeBuildArguments += @('-PrebuiltCliPath', $cliExe)
    }
    Invoke-Native -FilePath $pwshExecutable -ArgumentList $runtimeBuildArguments -Activity "pwsh $toolBuildScript"

    $runtimeStageFull = [System.IO.Path]::GetFullPath((Join-Path $repoRoot $toolRuntimeStage))
    if (-not (Test-Path -LiteralPath $runtimeStageFull -PathType Container)) {
        throw "[$currentToolId] runtime package was not staged where expected: $runtimeStageFull"
    }

    # ---- Surface build + pack --------------------------------------------
    $surfaceProjFull = if ([string]::IsNullOrWhiteSpace($toolSurfaceProj)) {
        ''
    } else {
        [System.IO.Path]::GetFullPath((Join-Path $repoRoot $toolSurfaceProj))
    }
    $surfaceOutputs  = @()
    if (-not [string]::IsNullOrWhiteSpace($surfaceProjFull) -and (Test-Path -LiteralPath $surfaceProjFull -PathType Leaf)) {
        Write-Host "==> [$currentToolId] Surface build + pack" -ForegroundColor Cyan
        # Local SDK packages deliberately keep a stable development version. Force
        # NuGet to re-evaluate their dependency graph after each SDK rebuild so a
        # changed package cannot be hidden by a stale project.assets.json file.
        Invoke-Native -FilePath $dotnet -ArgumentList @(
            'restore', $surfaceProjFull,
            '--force-evaluate',
            '--nologo',
            "-p:MyPowerToolsRepoRoot=$repoRoot"
        ) -Activity "dotnet restore --force-evaluate $toolSurfaceProj"
        # Pack to a per-tool staging folder so we can collect just the nupkg.
        $surfacePackOut = [System.IO.Path]::GetFullPath((Join-Path $repoRoot "tools\$currentToolId\artifacts\surface"))
        if (Test-Path -LiteralPath $surfacePackOut) {
            Remove-Item -LiteralPath $surfacePackOut -Recurse -Force
        }
        New-Item -ItemType Directory -Path $surfacePackOut -Force | Out-Null
        Invoke-Native -FilePath $dotnet -ArgumentList @(
            'pack', $surfaceProjFull,
            '--configuration', $Configuration,
            '--nologo',
            '--no-restore',
            '--maxcpucount',
            '-o', $surfacePackOut,
            "-p:MyPowerToolsRepoRoot=$repoRoot"
        ) -Activity "dotnet pack $toolSurfaceProj"

        $surfaceOutputs = @(Get-ChildItem -LiteralPath $surfacePackOut -Filter '*.nupkg' |
            ForEach-Object { $_.FullName })
        if ($surfaceOutputs.Count -eq 0) {
            throw "[$currentToolId] Surface pack produced no .nupkg under $surfacePackOut"
        }

        # The runtime package is what Runner discovers. Stage the actual Surface
        # assembly next to tool.json so the Shell can load the declared factory.
        $surfaceBuildOut = Join-Path (Split-Path -Parent $surfaceProjFull) "bin\$Configuration\net8.0"
        $surfaceRuntimeOut = Join-Path $runtimeStageFull $tool.SurfaceTarget
        Copy-SurfaceOutput -Source $surfaceBuildOut -Destination $surfaceRuntimeOut -AssemblyName $tool.SurfaceAssembly

    } elseif (-not [string]::IsNullOrWhiteSpace($surfaceProjFull)) {
        Write-Warning "[$currentToolId] Surface project not found at $surfaceProjFull; skipping Surface pack."
    }

    [pscustomobject]@{
        Tool             = $tool
        ToolId           = $currentToolId
        Version          = $toolVersion
        RuntimeStageFull = $runtimeStageFull
        SurfaceOutputs   = $surfaceOutputs
    }
}

function Invoke-ToolBuildPhase {
    param([object[]]$Tools, [hashtable]$Context, [int]$MaxWorkers)

    # Only these audited tools may use the two-worker schedule. An unknown
    # tool could share outputs with either lane, so fall back to fully serial.
    $independentToolIds = @('adb-forwarder', 'audio-relay', 'doubao-computer-use',
        'paste-image', 'screenshot', 'input-monitor', 'ime-manager',
        'screenease', 'smartbird-thermostat', 'xbrd')
    $serialToolIds = @('remote-notifications', 'remote-commands', 'local-lag-cleaner', 'nssm-manager',
        'file-transfer', 'remote-tool-gateway')
    $unknownTools = @($Tools | Where-Object { $_.Id -notin $independentToolIds -and $_.Id -notin $serialToolIds })
    if ($MaxWorkers -eq 1 -or $unknownTools.Count -gt 0) {
        foreach ($tool in $Tools) {
            $state = Invoke-ToolBuild -Tool $tool @Context
            if ($null -eq $state) {
                [void]$skippedOptionalTools.Add([string]$tool.Id)
                continue
            }
            $state
        }
        return
    }

    # Android staging and Platform/LocalLag writers stay in registry order.
    $pending = [System.Collections.Generic.List[object]]::new()
    foreach ($tool in $Tools) { $pending.Add($tool) }
    $active = [System.Collections.Generic.List[object]]::new()
    $jobs = [System.Collections.Generic.List[object]]::new()
    $states = @{}
    # Runspaces do not inherit functions or caller variables. Pass only the
    # helpers and immutable build context needed by one whole-tool worker.
    $definitions = @{
        'Invoke-Native' = ${function:Invoke-Native}.ToString()
        'Copy-SurfaceOutput' = ${function:Copy-SurfaceOutput}.ToString()
        'Invoke-ToolBuild' = ${function:Invoke-ToolBuild}.ToString()
    }
    try {
        while ($pending.Count -gt 0 -or $active.Count -gt 0) {
            while ($active.Count -lt $MaxWorkers -and $pending.Count -gt 0) {
                $serialBusy = @($active | Where-Object { $_.ToolId -notin $independentToolIds }).Count -gt 0
                $next = -1
                for ($i = 0; $i -lt $pending.Count; $i++) {
                    if (-not $serialBusy -or $pending[$i].Id -in $independentToolIds) {
                        $next = $i
                        break
                    }
                }
                if ($next -lt 0) { break }
                $tool = $pending[$next]
                $pending.RemoveAt($next)
                $job = Start-ThreadJob -StreamingHost $Host -ArgumentList $tool, $Context, $definitions -ScriptBlock {
                    param($Tool, $Context, $Definitions)
                    $ErrorActionPreference = 'Stop'
                    Set-StrictMode -Version Latest
                    foreach ($name in $Definitions.Keys) {
                        Set-Item -Path "Function:$name" -Value ([scriptblock]::Create($Definitions[$name]))
                    }
                    Invoke-ToolBuild -Tool $Tool @Context
                }
                $jobs.Add($job)
                $active.Add([pscustomobject]@{ ToolId = $tool.Id; Job = $job })
            }

            Wait-Job -Job @($active | ForEach-Object { $_.Job }) -Any | Out-Null
            foreach ($worker in @($active.ToArray())) {
                if ($worker.Job.State -notin @('Completed', 'Failed', 'Stopped')) { continue }
                # Native tools can write informational stderr even on exit 0.
                # Replay diagnostics without promoting them to terminating errors;
                # Invoke-Native checks exit codes, which fail the worker itself.
                $result = @(Receive-Job -Job $worker.Job -ErrorAction Continue 6>$null)
                if ($worker.Job.State -ne 'Completed') {
                    throw "[$($worker.ToolId)] build worker $($worker.Job.State): $($worker.Job.JobStateInfo.Reason)"
                }
                if ($result.Count -eq 0 -or ($result.Count -eq 1 -and $null -eq $result[0])) {
                    [void]$skippedOptionalTools.Add([string]$worker.ToolId)
                    [void]$active.Remove($worker)
                    continue
                }
                if ($result.Count -ne 1 -or
                    $result[0].ToolId -ne $worker.ToolId) {
                    throw "[$($worker.ToolId)] build worker did not return exactly one completed state."
                }
                $states[$worker.ToolId] = $result[0]
                [void]$active.Remove($worker)
            }
        }
    } finally {
        # Never abandon native child builds on failure: drain all started workers
        # before throwing, and never enter collection after a failed Phase A.
        foreach ($job in $jobs) {
            Wait-Job -Job $job | Out-Null
            Receive-Job -Job $job -ErrorAction Continue 6>$null | Out-Null
            Remove-Job -Job $job
        }
    }
    foreach ($tool in $Tools) {
        if ($states.ContainsKey($tool.Id)) {
            $states[$tool.Id]
        }
    }
}

# Phase A: runtime -> Surface -> staging stays sequential inside each worker.
# Shared writers are serialized; Phase B starts only after every worker succeeds.
$buildContext = @{
    repoRoot = $repoRoot
    Configuration = $Configuration
    Version = $Version
    dotnet = $dotnet
    cliExe = $cliExe
    prebuiltCliTools = $prebuiltCliTools
    pwshExecutable = $pwshExecutable
    strictToolSelection = $strictToolSelection
}
foreach ($state in @(Invoke-ToolBuildPhase -Tools $toolRegistry -Context $buildContext -MaxWorkers $MaxToolWorkers)) {
    [void]$toolBuildStates.Add($state)
}

# Phase B: collect every staged runtime package + Surface nupkg into artifacts/tools/<id>/<version>.
foreach ($state in $toolBuildStates) {
    $tool              = $state.Tool
    $currentToolId     = [string]$state.ToolId
    $toolVersion       = [string]$state.Version
    $runtimeStageFull  = [string]$state.RuntimeStageFull
    $surfaceOutputs    = @($state.SurfaceOutputs)

    # ---- Collect into artifacts/tools/<id>/<version> ---------------------
    $collectDir = Join-Path $OutputRoot $currentToolId $toolVersion
    if (Test-Path -LiteralPath $collectDir) {
        Remove-Item -LiteralPath $collectDir -Recurse -Force
    }
    New-Item -ItemType Directory -Path $collectDir -Force | Out-Null

    $runtimeCollect = Join-Path $collectDir 'runtime'
    Copy-DirectoryContents -Source $runtimeStageFull -Destination $runtimeCollect

    $surfaceCollect = Join-Path $collectDir 'surface'
    if ($surfaceOutputs.Count -gt 0) {
        New-Item -ItemType Directory -Path $surfaceCollect -Force | Out-Null
        foreach ($nupkg in $surfaceOutputs) {
            Copy-Item -LiteralPath $nupkg -Destination $surfaceCollect -Force
        }
    }

    # ---- Service Units ---------------------------------------------------
    # Publish each tool's declared Service Unit worker into the collection under
    # service-units/<unit-id>/ (bin + unit-manifest.json). The Suite consumes this
    # deployable payload directly; a separate package staging directory receives the
    # same layout below so the .mptpkg remains independently distributable without
    # duplicating workers inside the Runner module catalog.
    $serviceUnitIds = @()
    if ($tool.PSObject.Properties['ServiceUnits'] -and $tool.ServiceUnits.Count -gt 0) {
        foreach ($unit in $tool.ServiceUnits) {
            $unitProject  = Join-Path $repoRoot $unit.Project
            $unitManifest = Join-Path $repoRoot $unit.Manifest
            if (-not (Test-Path -LiteralPath $unitProject -PathType Leaf)) {
                throw "[$currentToolId] Service Unit project not found: $unitProject"
            }
            if (-not (Test-Path -LiteralPath $unitManifest -PathType Leaf)) {
                throw "[$currentToolId] Service Unit manifest not found: $unitManifest"
            }

            $unitCollectDir = Join-Path $collectDir "service-units\$($unit.UnitId)"
            $unitBinDir = Join-Path $unitCollectDir 'bin'
            Write-Host "==> [$currentToolId] Service Unit: $($unit.UnitId)" -ForegroundColor Cyan
            # Framework-dependent + RID so the worker runs against the product's
            # single shared runtime under Runtime\dotnet via DOTNET_ROOT, instead
            # of bundling one .NET runtime copy per Service Unit.
            Invoke-Native -FilePath $dotnet -ArgumentList @(
                'publish', $unitProject,
                '--configuration', $Configuration,
                '--runtime', 'win-x64',
                '--output', $unitBinDir,
                '--self-contained', 'false',
                '--maxcpucount',
                '--nologo', '--verbosity', 'minimal',
                '/p:DebugType=None',
                '/p:DebugSymbols=false',
                "-p:MyPowerToolsRepoRoot=$repoRoot"
            ) -Activity "dotnet publish Service Unit $($unit.UnitId)"
            Copy-Item -LiteralPath $unitManifest -Destination (Join-Path $unitCollectDir 'unit-manifest.json') -Force
            $serviceUnitIds += $unit.UnitId
        }
    }

    # Sign the module runtime exactly as Runner consumes it.
    Invoke-Native -FilePath $cliExe -ArgumentList @(
        'package', 'sign-local', $runtimeCollect
    ) -Activity "mpt package sign-local $currentToolId"

    # Build the independent package in its own staging root. It contains the signed
    # runtime plus every declared Service Unit and receives a fresh signature after
    # those files are added. The staging root is removed after compression.
    $packageStaging = Join-Path $collectDir '.package-staging'
    Copy-DirectoryContents -Source $runtimeCollect -Destination $packageStaging
    foreach ($unitId in $serviceUnitIds) {
        Copy-DirectoryContents `
            -Source (Join-Path $collectDir "service-units\$unitId") `
            -Destination (Join-Path $packageStaging "service-units\$unitId")
    }
    Get-ChildItem -LiteralPath $packageStaging -Recurse -Filter '*.pdb' -File |
        Remove-Item -Force
    Invoke-Native -FilePath $cliExe -ArgumentList @(
        'package', 'sign-local', $packageStaging
    ) -Activity "mpt package sign-local independent $currentToolId"

    $archiveZip = Join-Path $collectDir "$currentToolId-$toolVersion.zip"
    $packagePath = Join-Path $collectDir "$currentToolId-$toolVersion.mptpkg"
    Compress-Archive -Path (Join-Path $packageStaging '*') -DestinationPath $archiveZip -CompressionLevel Optimal
    Move-Item -LiteralPath $archiveZip -Destination $packagePath -Force
    Remove-Item -LiteralPath $packageStaging -Recurse -Force

    # ---- Source info for this tool submodule -----------------------------
    $submodulePath = [System.IO.Path]::GetFullPath((Join-Path $repoRoot "tools\$currentToolId"))
    $srcInfo = Get-SourceInfo -Path $submodulePath

    $artifactsRelative = @('runtime/', (Split-Path -Leaf $packagePath))
    if ($surfaceOutputs.Count -gt 0) { $artifactsRelative += @('surface/') }
    if ($serviceUnitIds.Count -gt 0) { $artifactsRelative += @('service-units/') }

    [void]$perToolManifest.Add([ordered]@{
        toolId       = $currentToolId
        version      = $toolVersion
        source       = $srcInfo
        artifacts    = $artifactsRelative
        serviceUnits = $serviceUnitIds
        output       = [System.IO.Path]::GetRelativePath($repoRoot, $collectDir).Replace('\', '/')
    })

    Write-Host "  OK [$currentToolId] -> $collectDir" -ForegroundColor Green
}

# ---------------------------------------------------------------------------
# 4) Source manifest
# ---------------------------------------------------------------------------
$superSource = Get-SourceInfo -Path $repoRoot

$manifest = [ordered]@{
    schemaVersion = 1
    generatedAt   = ([DateTimeOffset]::UtcNow).ToString('O')
    superproject  = $superSource
    tools         = $perToolManifest
    skippedOptionalTools = @($skippedOptionalTools)
}

$manifestPath = Join-Path $OutputRoot 'source-manifest.json'
$manifest | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $manifestPath -Encoding UTF8

Write-Host ''
Write-Host '==> Source manifest:' -ForegroundColor Cyan
Write-Host "    $manifestPath"
if ($skippedOptionalTools.Count -gt 0) {
    Write-Host "==> Skipped optional tools (not in this checkout): $($skippedOptionalTools -join ', ')" -ForegroundColor Yellow
}
Write-Host "==> Done. Built $($perToolManifest.Count) tool(s) -> $OutputRoot" -ForegroundColor Green
