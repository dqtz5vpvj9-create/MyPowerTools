<#
.SYNOPSIS
  Publishes the Windows product layout (portable package, optional Inno Setup installer,
  source bundle) under artifacts/release/.

.DESCRIPTION
  Orchestrates the Full and Web Windows release publishes:

    1. Builds the local SDK bundles (build-sdk.ps1) and every first-party tool package
       (build-tool-packages.ps1) under artifacts/release/module-packages.
    2. Publishes Runner, Shell, Cli, ElevatedBroker,
       ServiceManager and the App launcher as framework-dependent win-x64
       binaries. Full carries a private .NET runtime; Web can use a compatible
       registered .NET 10 runtime or download an application-private component.
    3. Stages Service Units, modules, schemas, ui, assets, templates and the user-facing
       maintenance scripts into artifacts/release/win-x64, validates the module packages
       and writes build-provenance.json.
    4. Produces the selected ZIP/feed/installer assets. Web also produces a signed
       runtime component manifest and component archives.

.NOTES
  Product apphosts search Runtime\dotnet first and the machine-registered runtime
  second. Child process environment is constructed explicitly. No account-level
  DOTNET_ROOT value is created. Debug symbols are stripped from release layouts.

.PARAMETER PortableOnly
  Skip the Inno Setup installer and source bundle; produce only the portable layout + ZIP.

.PARAMETER LayoutOnly
  Prepare and validate the Full installation directory and its embedded manifest only.
  Used by source installs that do not consume ZIP, OTA, or release assets.

.EXAMPLE
  pwsh scripts/publish-windows.ps1
.EXAMPLE
  pwsh scripts/publish-windows.ps1 -PortableOnly
.EXAMPLE
  pwsh scripts/publish-windows.ps1 -Distribution Velopack -Channel nightly
  Use publish-windows-velopack.ps1 directly for delta history and GitHub upload options.
#>
[CmdletBinding()]
param(
    [switch]$PortableOnly,
    [switch]$LayoutOnly,
    [ValidateSet('Full', 'Web', 'All', 'Velopack')]
    [string]$Distribution = 'Full',
    [string]$Version = '',
    [ValidateSet('stable', 'nightly', 'local')]
    [string]$Channel = '',
    [string]$SigningKeyPath = '',
    [string]$SigningKeyBase64 = '',
    [switch]$AllowUnsigned,
    [string]$OtaHistoryDir = '',
    [switch]$PreferGitTag
)

$ErrorActionPreference = 'Stop'

if ($LayoutOnly -and ($PortableOnly -or $Distribution -ne 'Full')) {
    throw 'LayoutOnly requires the Full distribution and cannot be combined with PortableOnly.'
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Artifacts = Join-Path $RepoRoot 'artifacts\release'
$isWebDistribution = $Distribution -eq 'Web'
$PublishRoot = Join-Path $Artifacts $(if ($isWebDistribution) { 'win-x64-core' } else { 'win-x64' })
$ZipPath = Join-Path $Artifacts $(if ($isWebDistribution) { 'MyPowerTools-core-win-x64.zip' } else { 'MyPowerTools-win-x64.zip' })
$InstallerScript = Join-Path $RepoRoot $(if ($isWebDistribution) { 'installer\MyPowerTools.Web.iss' } else { 'installer\MyPowerTools.iss' })
$ModuleStagingRoot = Join-Path $Artifacts 'module-packages'
$ManifestAssetPath = Join-Path $Artifacts $(if ($isWebDistribution) { 'MyPowerTools-core-win-x64.manifest.json' } else { 'MyPowerTools-win-x64.manifest.json' })
$DeltaOutputRoot = Join-Path $Artifacts $(if ($isWebDistribution) { 'ota-web' } else { 'ota' })

if ([string]::IsNullOrWhiteSpace($Version)) {
    $versionScript = Join-Path $PSScriptRoot 'get-product-version.ps1'
    $versionParams = @{ RepoRoot = $RepoRoot }
    if ($PreferGitTag) {
        $versionParams.PreferGitTag = $true
    }
    $versionOutput = @(& $versionScript @versionParams | ForEach-Object { [string]$_ })
    $versionObject = ($versionOutput -join [Environment]::NewLine) | ConvertFrom-Json
    $Version = [string]$versionObject.version
    if (-not $PSBoundParameters.ContainsKey('Channel')) {
        $Channel = [string]$versionObject.channel
    }
}
if ([string]::IsNullOrWhiteSpace($Channel)) {
    $Channel = 'stable'
}
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') {
    throw "Invalid release version '$Version'."
}
if ($Distribution -eq 'Velopack') {
    if ($PortableOnly) { throw 'PortableOnly is supported by the Full and Web distributions.' }
    $velopackChannel = if ($Channel -eq 'nightly') { 'win-nightly' } else { 'win' }
    & (Join-Path $PSScriptRoot 'publish-windows-velopack.ps1') -Version $Version -Channel $velopackChannel
    return
}
if ([string]::IsNullOrWhiteSpace($OtaHistoryDir)) {
    $OtaHistoryDir = Join-Path $RepoRoot 'ota-history'
}

$signingKeyBytes = $null
if (-not [string]::IsNullOrWhiteSpace($SigningKeyPath)) {
    $signingKeyFull = [IO.Path]::GetFullPath($SigningKeyPath)
    if (-not (Test-Path -LiteralPath $signingKeyFull -PathType Leaf)) {
        throw "Ed25519 signing key file does not exist: $signingKeyFull"
    }
    $SigningKeyBase64 = [IO.File]::ReadAllText(
        $signingKeyFull,
        [Text.UTF8Encoding]::new($false))
}
if (-not [string]::IsNullOrWhiteSpace($SigningKeyBase64)) {
    $keyText = $SigningKeyBase64.Trim()
    if ($keyText -match '^[0-9a-fA-F]{64}$') {
        $signingKeyBytes = [byte[]]::new(32)
        for ($index = 0; $index -lt 32; $index++) {
            $signingKeyBytes[$index] = [Convert]::ToByte($keyText.Substring($index * 2, 2), 16)
        }
    } else {
        $signingKeyBytes = [Convert]::FromBase64String($keyText)
        if ($signingKeyBytes.Length -ne 32) {
            throw 'Ed25519 signing key must be a 32-byte seed encoded as 64 hex characters or base64.'
        }
    }
}

if ($Distribution -eq 'All') {
    foreach ($mode in @('Full', 'Web')) {
        $publishParams = @{
            Distribution = $mode
            Version = $Version
            Channel = $Channel
            OtaHistoryDir = $OtaHistoryDir
        }
        if ($PortableOnly) { $publishParams.PortableOnly = $true }
        if ($AllowUnsigned) { $publishParams.AllowUnsigned = $true }
        if ($PreferGitTag) { $publishParams.PreferGitTag = $true }
        if (-not [string]::IsNullOrWhiteSpace($SigningKeyBase64)) {
            $publishParams.SigningKeyBase64 = $SigningKeyBase64
        }
        & $PSCommandPath @publishParams
    }
    return
}

if ($isWebDistribution) {
    $fullProvenancePath = Join-Path $Artifacts 'win-x64\build-provenance.json'
    $fullReady = $false
    if (Test-Path -LiteralPath $fullProvenancePath -PathType Leaf) {
        $fullProvenance = Get-Content -LiteralPath $fullProvenancePath -Raw | ConvertFrom-Json
        $fullReady = [string]$fullProvenance.version -eq $Version -and
            [string]$fullProvenance.distributionMode -eq 'full'
    }
    if (-not $fullReady) {
        Write-Host 'Preparing the matching Full layout used to build runtime component archives.'
        $fullParams = @{
            Distribution = 'Full'
            Version = $Version
            Channel = $Channel
            OtaHistoryDir = $OtaHistoryDir
            PortableOnly = $true
        }
        if ($AllowUnsigned) { $fullParams.AllowUnsigned = $true }
        if (-not [string]::IsNullOrWhiteSpace($SigningKeyBase64)) {
            $fullParams.SigningKeyBase64 = $SigningKeyBase64
        }
        & $PSCommandPath @fullParams
    }
}

function Remove-NonWindowsAvaloniaArtifacts {
    param(
        [Parameter(Mandatory = $true)][string]$RootPath,
        [string]$TargetRid = 'win-x64'
    )
    if (-not (Test-Path -LiteralPath $RootPath -PathType Container)) { return }
    $pruneFiles = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($name in @(
        'Avalonia.X11.dll', 'Avalonia.FreeDesktop.dll', 'Avalonia.FreeDesktop.AtSpi.dll',
        'Tmds.DBus.Protocol.dll', 'Avalonia.Native.dll', 'Avalonia.Metal.dll', 'Avalonia.Vulkan.dll',
        'Avalonia.DesignerSupport.dll', 'Avalonia.Remote.Protocol.dll',
        'MyPowerTools.Platform.Linux.dll', 'MyPowerTools.Platform.Mac.dll'
    )) { [void]$pruneFiles.Add($name) }
    $stripExts = @('.pdb', '.xml', '.dbg', '.so', '.dylib', '.a')
    $pruned = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
    foreach ($f in (Get-ChildItem -LiteralPath $RootPath -Recurse -File -ErrorAction SilentlyContinue)) {
        if ($pruneFiles.Contains($f.Name) -or ($stripExts -contains $f.Extension.ToLowerInvariant())) {
            [void]$pruned.Add($f.Name)
            Remove-Item -LiteralPath $f.FullName -Force -ErrorAction SilentlyContinue
        }
    }
    $runtimesDir = Join-Path $RootPath 'runtimes'
    if (Test-Path -LiteralPath $runtimesDir -PathType Container) {
        $allowed = @($TargetRid.ToLowerInvariant(), 'win')
        foreach ($d in (Get-ChildItem -LiteralPath $runtimesDir -Directory -ErrorAction SilentlyContinue)) {
            if ($allowed -notcontains $d.Name.ToLowerInvariant()) {
                foreach ($nf in (Get-ChildItem -LiteralPath $d.FullName -Recurse -File -ErrorAction SilentlyContinue)) { [void]$pruned.Add($nf.Name) }
                Remove-Item -LiteralPath $d.FullName -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }
    if ($pruned.Count -eq 0) { return }
    foreach ($deps in (Get-ChildItem -LiteralPath $RootPath -Recurse -Filter '*.deps.json' -File -ErrorAction SilentlyContinue)) {
        try {
            $doc = Get-Content -LiteralPath $deps.FullName -Raw -Encoding UTF8 | ConvertFrom-Json -AsHashtable
            $changed = $false
            if ($doc -and $doc.ContainsKey('targets') -and $doc['targets'] -is [hashtable]) {
                foreach ($tk in @($doc['targets'].Keys)) {
                    $tmap = $doc['targets'][$tk]
                    if ($tmap -isnot [hashtable]) { continue }
                    foreach ($lk in @($tmap.Keys)) {
                        $lib = $tmap[$lk]
                        if ($lib -isnot [hashtable]) { continue }
                        foreach ($sec in @('runtime', 'native', 'runtimeTargets')) {
                            if ($lib.ContainsKey($sec) -and $lib[$sec] -is [hashtable]) {
                                foreach ($ak in @($lib[$sec].Keys)) {
                                    $leaf = [System.IO.Path]::GetFileName($ak)
                                    if ($pruned.Contains($leaf)) {
                                        $lib[$sec].Remove($ak)
                                        $changed = $true
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if ($changed) {
                $doc | ConvertTo-Json -Depth 16 | Set-Content -LiteralPath $deps.FullName -Encoding UTF8
            }
        } catch {}
    }
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$ArgumentList
    )

    & $FilePath @ArgumentList
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) {
        throw "$FilePath failed with exit code $exitCode."
    }
}

function Write-Sha256File {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "Cannot write SHA256 for missing file: $Path"
    }

    $hash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    "$hash  $([System.IO.Path]::GetFileName($Path))" |
        Set-Content -LiteralPath "$Path.sha256" -Encoding ASCII
}

function Find-InnoCompiler {
    $command = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($command) {
        return $command.Source
    }

    $candidates = @(
        (Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe'),
        (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe')
    )

    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }

    return $null
}

function Copy-DirectoryWithoutBuildArtifacts {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    $sourceFull = [System.IO.Path]::GetFullPath($Source)
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null

    Get-ChildItem -LiteralPath $sourceFull -Recurse -Force | ForEach-Object {
        $relative = $_.FullName.Substring($sourceFull.Length).TrimStart([System.IO.Path]::DirectorySeparatorChar, [System.IO.Path]::AltDirectorySeparatorChar)
        $segments = $relative -split '[\\/]'
        if (-not ($segments -contains 'bin' -or $segments -contains 'obj')) {
            if ($_.PSIsContainer) {
                $target = Join-Path $Destination $relative
                New-Item -ItemType Directory -Path $target -Force | Out-Null
            } else {
                $target = Join-Path $Destination $relative
                $targetParent = Split-Path -Parent $target
                New-Item -ItemType Directory -Path $targetParent -Force | Out-Null
                Copy-Item -LiteralPath $_.FullName -Destination $target -Force
            }
        }
    }
}

function Copy-DirectoryContents {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        throw "Source directory is missing: $Source"
    }
    New-Item -ItemType Directory -Path $Destination -Force | Out-Null
    foreach ($item in Get-ChildItem -LiteralPath $Source -Force) {
        Copy-Item -LiteralPath $item.FullName -Destination $Destination -Recurse -Force
    }
}

function Assert-DirectoryMatches {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    $sourceFull = [System.IO.Path]::GetFullPath($Source)
    $destinationFull = [System.IO.Path]::GetFullPath($Destination)
    $sourceFiles = @(Get-ChildItem -LiteralPath $sourceFull -Recurse -File -Force)
    $destinationFiles = @(Get-ChildItem -LiteralPath $destinationFull -Recurse -File -Force)
    if ($sourceFiles.Count -ne $destinationFiles.Count) {
        throw "Published directory file count differs. Source=$sourceFull ($($sourceFiles.Count)) Destination=$destinationFull ($($destinationFiles.Count))"
    }

    foreach ($sourceFile in $sourceFiles) {
        $relative = $sourceFile.FullName.Substring($sourceFull.Length).TrimStart(
            [System.IO.Path]::DirectorySeparatorChar,
            [System.IO.Path]::AltDirectorySeparatorChar)
        $destinationFile = Join-Path $destinationFull $relative
        if (-not (Test-Path -LiteralPath $destinationFile -PathType Leaf)) {
            throw "Published file is missing: $destinationFile"
        }

        $sourceHash = (Get-FileHash -LiteralPath $sourceFile.FullName -Algorithm SHA256).Hash
        $destinationHash = (Get-FileHash -LiteralPath $destinationFile -Algorithm SHA256).Hash
        if (-not $sourceHash.Equals($destinationHash, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Published file hash differs: $relative"
        }
    }
}


Set-Location -LiteralPath $RepoRoot
New-Item -ItemType Directory -Path $Artifacts -Force | Out-Null

$ArtifactsFull = [System.IO.Path]::GetFullPath($Artifacts)
$PublishRootFull = [System.IO.Path]::GetFullPath($PublishRoot)
$ModuleStagingRootFull = [System.IO.Path]::GetFullPath($ModuleStagingRoot)
if ($PublishRootFull.StartsWith($ArtifactsFull, [System.StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $PublishRoot)) {
    Get-ChildItem -LiteralPath $PublishRoot -Force | Remove-Item -Recurse -Force
}

New-Item -ItemType Directory -Path $PublishRoot -Force | Out-Null
if (-not $ModuleStagingRootFull.StartsWith($ArtifactsFull, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Module staging path must stay under release artifacts: $ModuleStagingRootFull"
}
$reusableFullToolSnapshot = $isWebDistribution -and
    (Test-Path -LiteralPath $ModuleStagingRootFull -PathType Container) -and
    (Test-Path -LiteralPath (Join-Path $RepoRoot 'artifacts\tool-package-build\source-manifest.json') -PathType Leaf)
if ($reusableFullToolSnapshot) {
    Write-Host 'Reusing the matching Full tool-package snapshot for the Web core.'
} else {
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
        '-NoLogo', '-NoProfile', '-NonInteractive',
        '-File', (Join-Path $PSScriptRoot 'build-sdk.ps1'))
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
        '-NoLogo', '-NoProfile', '-NonInteractive',
        '-File', (Join-Path $PSScriptRoot 'build-tool-packages.ps1'),
        '-RepoRoot', $RepoRoot,
        '-OutputRoot', $ModuleStagingRootFull,
        '-SkipSdk')
}

Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.Runner\MyPowerTools.Runner.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'Runner'))
Remove-NonWindowsAvaloniaArtifacts -RootPath (Join-Path $PublishRoot 'Runner') -TargetRid 'win-x64'
$shellReadyToRun = -not $isWebDistribution
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.Shell.Avalonia\MyPowerTools.Shell.Avalonia.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', "-p:PublishReadyToRun=$($shellReadyToRun.ToString().ToLowerInvariant())", "-p:PublishReadyToRunComposite=$($shellReadyToRun.ToString().ToLowerInvariant())", '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'Shell'))
Remove-NonWindowsAvaloniaArtifacts -RootPath (Join-Path $PublishRoot 'Shell') -TargetRid 'win-x64'
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.Cli\MyPowerTools.Cli.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'Cli'))
Remove-NonWindowsAvaloniaArtifacts -RootPath (Join-Path $PublishRoot 'Cli') -TargetRid 'win-x64'
# Reuse the published CLI without another restore/build or an assembled private runtime.
Invoke-Native -FilePath 'dotnet' -ArgumentList @(
    (Join-Path $PublishRoot 'Cli\MyPowerTools.Cli.dll'),
    'package', 'sign-local', $ModuleStagingRootFull)
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.ElevatedBroker\MyPowerTools.ElevatedBroker.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:PublishAot=false', '-p:PublishSingleFile=true', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'Broker'))
Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', (Join-Path $PSScriptRoot 'validate-elevated-broker.ps1'), '-BrokerDirectory', (Join-Path $PublishRoot 'Broker'))
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.InputRemapHost\MyPowerTools.InputRemapHost.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:PublishAot=false', '-p:PublishSingleFile=true', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'InputRemap'))
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.ServiceManager\MyPowerTools.ServiceManager.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', (Join-Path $PublishRoot 'ServiceManager'))
Remove-NonWindowsAvaloniaArtifacts -RootPath (Join-Path $PublishRoot 'ServiceManager') -TargetRid 'win-x64'

$toolBuildManifestPath = Join-Path $RepoRoot 'artifacts\tool-package-build\source-manifest.json'
if (-not (Test-Path -LiteralPath $toolBuildManifestPath -PathType Leaf)) {
    throw "Fresh tool build manifest is missing: $toolBuildManifestPath"
}
$toolBuildManifest = Get-Content -LiteralPath $toolBuildManifestPath -Raw | ConvertFrom-Json
$publishedServiceUnitsRoot = Join-Path $PublishRoot 'service-units'
New-Item -ItemType Directory -Path $publishedServiceUnitsRoot -Force | Out-Null
foreach ($tool in @($toolBuildManifest.tools)) {
    $toolOutput = Join-Path $RepoRoot ([string]$tool.output -replace '/', '\')
    $toolServiceUnits = Join-Path $toolOutput 'service-units'
    if (-not (Test-Path -LiteralPath $toolServiceUnits -PathType Container)) {
        continue
    }
    foreach ($unitDirectory in Get-ChildItem -LiteralPath $toolServiceUnits -Directory) {
        $destination = Join-Path $publishedServiceUnitsRoot $unitDirectory.Name
        if (Test-Path -LiteralPath $destination) {
            throw "Duplicate Service Unit id in release payload: $($unitDirectory.Name)"
        }
        Copy-Item -LiteralPath $unitDirectory.FullName -Destination $destination -Recurse -Force
    }
}
$ddnsUnitSource = Join-Path $RepoRoot 'tools\ddns\service-units\ddns.service'
if (Test-Path -LiteralPath $ddnsUnitSource -PathType Container) {
    $ddnsUnitDestination = Join-Path $publishedServiceUnitsRoot 'ddns.service'
    if (Test-Path -LiteralPath $ddnsUnitDestination) {
        throw "Duplicate Service Unit id in release payload: ddns.service"
    }
    Copy-Item -LiteralPath $ddnsUnitSource -Destination $ddnsUnitDestination -Recurse -Force
    Copy-Item -LiteralPath (Join-Path $RepoRoot 'tools\ddns\ddns.ps1') `
        -Destination (Join-Path $ddnsUnitDestination 'bin\ddns.ps1') -Force
}
$LauncherPublishRoot = Join-Path $PublishRoot 'App'
Invoke-Native -FilePath 'dotnet' -ArgumentList @('publish', 'src\MyPowerTools.App\MyPowerTools.App.csproj', '-c', 'Release', '-r', 'win-x64', '--self-contained', 'false', '-p:PublishAot=false', '-p:PublishSingleFile=true', '-p:OptimizationPreference=Speed', '-p:DebugType=None', '-p:DebugSymbols=false', '-o', $LauncherPublishRoot)
Copy-Item -LiteralPath (Join-Path $LauncherPublishRoot 'MyPowerTools.exe') -Destination (Join-Path $PublishRoot 'MyPowerTools.exe') -Force
Remove-Item -LiteralPath $LauncherPublishRoot -Recurse -Force

# Full carries one application-private .NET runtime for every framework-dependent
# process. Apphosts resolve it through AppRelative;EnvironmentVariables;Global and
# child launchers pass the private root only in the target process environment.
if (-not $isWebDistribution) {
$sharedRuntimeRoot = Join-Path $PublishRoot 'Runtime\dotnet'
$dotnetCommand = Get-Command 'dotnet.exe' -CommandType Application -ErrorAction Stop |
    Select-Object -First 1
$dotnetInstallRoot = Split-Path -Parent $dotnetCommand.Source
$fxrCandidates = @(
    Get-ChildItem -LiteralPath (Join-Path $dotnetInstallRoot 'host\fxr') -Directory |
        Where-Object { $_.Name -match '^(?:8|9|1\d)\.\d+\.\d+$' } |
        Sort-Object { [version]$_.Name } -Descending)
if ($fxrCandidates.Count -eq 0) {
    throw "No .NET 8+ runtime was found under $dotnetInstallRoot\host\fxr"
}
$runtimeVersion = [string]$fxrCandidates[0].Name
foreach ($framework in @(
    'Microsoft.NETCore.App',
    'Microsoft.AspNetCore.App',
    'Microsoft.WindowsDesktop.App')) {
    $frameworkSource = Join-Path $dotnetInstallRoot "shared\$framework\$runtimeVersion"
    if (-not (Test-Path -LiteralPath $frameworkSource -PathType Container)) {
        throw "Shared framework $framework $runtimeVersion is missing under $dotnetInstallRoot\shared"
    }
    $frameworkDestination = Join-Path $sharedRuntimeRoot "shared\$framework\$runtimeVersion"
    New-Item -ItemType Directory -Path $frameworkDestination -Force | Out-Null
    Copy-Item -Path (Join-Path $frameworkSource '*') -Destination $frameworkDestination -Recurse -Force
}
$hostFxrSource = Join-Path $dotnetInstallRoot "host\fxr\$runtimeVersion"
$hostFxrDestination = Join-Path $sharedRuntimeRoot "host\fxr\$runtimeVersion"
New-Item -ItemType Directory -Path $hostFxrDestination -Force | Out-Null
Copy-Item -Path (Join-Path $hostFxrSource '*') -Destination $hostFxrDestination -Force
if (-not (Test-Path -LiteralPath (Join-Path $hostFxrDestination 'hostfxr.dll') -PathType Leaf)) {
    throw "Shared runtime carrier is missing hostfxr.dll under $hostFxrDestination"
}
}

Copy-DirectoryContents -Source $ModuleStagingRootFull -Destination (Join-Path $PublishRoot 'modules')
Copy-Item -Path (Join-Path $RepoRoot 'schemas') -Destination (Join-Path $PublishRoot 'schemas') -Recurse -Force
Copy-Item -Path (Join-Path $RepoRoot 'ui') -Destination (Join-Path $PublishRoot 'ui') -Recurse -Force
Assert-DirectoryMatches -Source $ModuleStagingRootFull -Destination (Join-Path $PublishRoot 'modules')
Assert-DirectoryMatches -Source (Join-Path $RepoRoot 'schemas') -Destination (Join-Path $PublishRoot 'schemas')
Copy-DirectoryWithoutBuildArtifacts -Source (Join-Path $RepoRoot 'assets') -Destination (Join-Path $PublishRoot 'assets')
Copy-DirectoryWithoutBuildArtifacts -Source (Join-Path $RepoRoot 'templates') -Destination (Join-Path $PublishRoot 'templates')
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\install-windows.ps1') -Destination (Join-Path $PublishRoot 'install-windows.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\uninstall-windows.ps1') -Destination (Join-Path $PublishRoot 'uninstall-windows.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\configure-user-services.ps1') -Destination (Join-Path $PublishRoot 'configure-user-services.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\start-user-runtime.ps1') -Destination (Join-Path $PublishRoot 'start-user-runtime.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\runtime-environment.ps1') -Destination (Join-Path $PublishRoot 'runtime-environment.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\new-ota-file-manifest.ps1') -Destination (Join-Path $PublishRoot 'new-ota-file-manifest.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\new-ota-delta-package.ps1') -Destination (Join-Path $PublishRoot 'new-ota-delta-package.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\invoke-ota-update.ps1') -Destination (Join-Path $PublishRoot 'invoke-ota-update.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\ota-update.ps1') -Destination (Join-Path $PublishRoot 'ota-update.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\package-ota-update.ps1') -Destination (Join-Path $PublishRoot 'package-ota-update.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\ed25519.cs') -Destination (Join-Path $PublishRoot 'ed25519.cs') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\Start-MyPowerTools.cmd') -Destination (Join-Path $PublishRoot 'Start-MyPowerTools.cmd') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'scripts\Manage-DoubaoRuntime.ps1') -Destination (Join-Path $PublishRoot 'Manage-DoubaoRuntime.ps1') -Force
Copy-Item -LiteralPath (Join-Path $RepoRoot 'START_HERE.md') -Destination (Join-Path $PublishRoot 'START_HERE.md') -Force
if (-not $isWebDistribution) {
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
        '-NoLogo',
        '-NoProfile',
        '-NonInteractive',
        '-File',
        (Join-Path $PSScriptRoot 'stage-tool-runtimes.ps1'),
        '-PublishRoot',
        $PublishRoot)
}

# Release hygiene: debug symbols are never shipped in the product layout.
$publishRootFull = [IO.Path]::GetFullPath($PublishRoot).TrimEnd(
    [IO.Path]::DirectorySeparatorChar,
    [IO.Path]::AltDirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
Get-ChildItem -LiteralPath $PublishRoot -Recurse -Filter '*.pdb' -File |
    ForEach-Object {
        if (-not $_.FullName.StartsWith($publishRootFull, [StringComparison]::OrdinalIgnoreCase)) {
            throw "PDB path escaped the publish root: $($_.FullName)"
        }
        Remove-Item -LiteralPath $_.FullName -Force
    }

$packageByTool = @{
    'audio-relay' = 'audio-relay'
    'remote-tool-gateway' = 'remote-tool-gateway'
    'file-transfer' = 'file-transfer'
    'adb-forwarder' = 'adb-forwarder'
    'remote-notifications' = 'android-tools-suite'
    'remote-commands' = 'android-tools-suite'
    'process-monitor' = 'android-tools-suite'
    'paste-image' = 'paste-image'
    'screenshot' = 'screenshot'
    'input-monitor' = 'input-monitor'
    'local-lag-cleaner' = 'local-lag-cleaner'
    'ime-manager' = 'ime-manager'
    'nssm-manager' = 'nssm-manager'
    'screenease' = 'screenease'
    'smartbird-thermostat' = 'smartbird-thermostat'
    'xbrd' = 'xbrd'
    'doubao-computer-use' = 'doubao-agent'
}
$toolProvenance = foreach ($toolId in $packageByTool.Keys | Sort-Object) {
    $toolRoot = Join-Path $RepoRoot "tools\$toolId"
    $releaseContract = Get-Content -Raw -LiteralPath (Join-Path $toolRoot 'tool-release.json') | ConvertFrom-Json
    $submoduleCommit = (& git -C $toolRoot rev-parse HEAD).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw "Unable to resolve submodule commit for $toolId"
    }
    $packageId = $packageByTool[$toolId]
    $packageHashesPath = Join-Path $PublishRoot "modules\$packageId\shared\package.hashes.json"
    [ordered]@{
        toolId = $toolId
        status = if ($releaseContract.status) { [string]$releaseContract.status } else { 'active' }
        submoduleCommit = $submoduleCommit
        packageId = $packageId
        packageHashesSha256 = if (Test-Path -LiteralPath $packageHashesPath) {
            (Get-FileHash -LiteralPath $packageHashesPath -Algorithm SHA256).Hash.ToLowerInvariant()
        } else { $null }
    }
}
$provenance = [ordered]@{
    schemaVersion = 2
    version = $Version
    channel = $Channel
    distributionMode = $(if ($isWebDistribution) { 'web' } else { 'full' })
    repository = 'https://github.com/dqtz5vpvj9-create/MyPowerTools'
    generatedAtUtc = [DateTimeOffset]::UtcNow.ToString('O')
    buildSource = 'tools/* submodules'
    shellToolSource = 'linked from tools/*/current-integration'
    smartBirdRuntimeSource = 'tools/smartbird-thermostat/original-source'
    doubaoRuntimeSource = 'tools/doubao-computer-use/original-source/computer_use'
    windowsShell = [ordered]@{
        runtimeIdentifier = 'win-x64'
        selfContained = $false
        publishReadyToRun = $shellReadyToRun
        publishReadyToRunComposite = $shellReadyToRun
        files = [ordered]@{
            executableSha256 = (Get-FileHash -LiteralPath (Join-Path $PublishRoot 'Shell\MyPowerTools.Shell.Avalonia.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
            assemblySha256 = (Get-FileHash -LiteralPath (Join-Path $PublishRoot 'Shell\MyPowerTools.Shell.Avalonia.dll') -Algorithm SHA256).Hash.ToLowerInvariant()
            runtimeConfigSha256 = (Get-FileHash -LiteralPath (Join-Path $PublishRoot 'Shell\MyPowerTools.Shell.Avalonia.runtimeconfig.json') -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    tools = @($toolProvenance)
}
$provenance | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath (Join-Path $PublishRoot 'build-provenance.json') -Encoding UTF8

$publicKeyHex = ''
if ($null -ne $signingKeyBytes) {
    Add-Type -Path (Join-Path $PSScriptRoot 'ed25519.cs')
    $publicKeyBytes = [Mpt.Ed25519]::PublicKeyFromPrivate($signingKeyBytes)
    $publicKeyHex = ($publicKeyBytes | ForEach-Object { $_.ToString('x2') }) -join ''
    $publicKeyFile = Join-Path $PublishRoot 'ota-signing-public-key.txt'
    [IO.File]::WriteAllText(
        $publicKeyFile,
        "$publicKeyHex`n",
        [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText(
        (Join-Path $Artifacts 'ota-signing-public-key.txt'),
        "$publicKeyHex`n",
        [Text.UTF8Encoding]::new($false))
}

Invoke-Native -FilePath (Join-Path $PublishRoot 'Cli\MyPowerTools.Cli.exe') -ArgumentList @(
    'validate',
    (Join-Path $PublishRoot 'modules'),
    '--schemas',
    (Join-Path $PublishRoot 'schemas'))

if (-not $LayoutOnly -and (Test-Path -LiteralPath $ZipPath)) {
    Remove-Item -LiteralPath $ZipPath -Force
}

Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
    '-NoLogo', '-NoProfile', '-NonInteractive',
    '-File', (Join-Path $PSScriptRoot 'new-ota-file-manifest.ps1'),
    '-Root', $PublishRoot,
    '-OutputPath', $ManifestAssetPath,
    '-Version', $Version)
$embeddedManifestName = if ($isWebDistribution) {
    'MyPowerTools-core-win-x64.manifest.json'
} else {
    'MyPowerTools-win-x64.manifest.json'
}
Copy-Item -LiteralPath $ManifestAssetPath -Destination (
    Join-Path $PublishRoot $embeddedManifestName) -Force

if ($LayoutOnly) {
    Write-Host "Validated installation layout ready at $PublishRoot"
    return
}

[void](& (Join-Path $PSScriptRoot 'compress-release-zip.ps1') -Root $PublishRoot -OutputPath $ZipPath)
Write-Sha256File -Path $ZipPath

if ($isWebDistribution) {
    $componentParams = @{
        FullRoot = Join-Path $Artifacts 'win-x64'
        CoreZipPath = $ZipPath
        OutputRoot = Join-Path $Artifacts 'runtime-components'
        Version = $Version
        AllowUnsigned = $AllowUnsigned
    }
    if ($null -ne $signingKeyBytes) {
        $componentParams.SigningKeyBase64 = [Convert]::ToBase64String($signingKeyBytes)
    }
    [void](& (Join-Path $PSScriptRoot 'new-runtime-components.ps1') @componentParams)
}

New-Item -ItemType Directory -Path $DeltaOutputRoot -Force | Out-Null
$deltaPackages = [Collections.Generic.List[string]]::new()
if (Test-Path -LiteralPath $OtaHistoryDir -PathType Container) {
    $historicalByVersion = @{}
    foreach ($historicalManifest in Get-ChildItem -LiteralPath $OtaHistoryDir -Filter '*.manifest.json' -File) {
        $historicalIsWeb = $historicalManifest.Name -like '*core-win-x64*'
        if ($historicalIsWeb -ne $isWebDistribution) {
            continue
        }
        $historical = Get-Content -LiteralPath $historicalManifest.FullName -Raw | ConvertFrom-Json
        $fromVersion = [string]$historical.version
        if ([string]::IsNullOrWhiteSpace($fromVersion) -or $fromVersion -eq $Version) {
            continue
        }
        if ($fromVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') {
            throw "Historical OTA manifest has an invalid version: $($historicalManifest.FullName)"
        }
        if (-not $historicalByVersion.ContainsKey($fromVersion)) {
            $historicalByVersion[$fromVersion] = $historicalManifest.FullName
        }
    }
    $selectedHistory = @(
        $historicalByVersion.Keys |
        Sort-Object { [version]$_ } -Descending |
        Select-Object -First 3
    )
    foreach ($fromVersion in $selectedHistory) {
        $deltaName = if ($isWebDistribution) {
            "MyPowerTools-core-$fromVersion-to-$Version.ota.zip"
        } else {
            "MyPowerTools-$fromVersion-to-$Version.ota.zip"
        }
        $deltaPath = Join-Path $DeltaOutputRoot $deltaName
        $deltaParams = @{
            SourceRoot = $PublishRoot
            SourceManifestPath = $ManifestAssetPath
            TargetManifestPath = [string]$historicalByVersion[$fromVersion]
            OutputPath = $deltaPath
        }
        [void](& (Join-Path $PSScriptRoot 'new-ota-delta-package.ps1') @deltaParams)
        $deltaPackages.Add($deltaPath)
    }
}

$feedParams = @{
    Version = $Version
    Channel = $Channel
    FullZipPath = $ZipPath
    FullManifestPath = $ManifestAssetPath
    DeltaPackages = $deltaPackages.ToArray()
    OutputPath = Join-Path $Artifacts $(if ($isWebDistribution) { "channel-$Channel-web.json" } else { "channel-$Channel.json" })
    AllowUnsigned = $AllowUnsigned
}
if ($null -ne $signingKeyBytes) {
    $feedParams.SigningKeyBase64 = [Convert]::ToBase64String($signingKeyBytes)
    $feedParams.PublicKeyOutputPath = Join-Path $Artifacts "ota-signing-public-key-$Channel.txt"
}
[void](& (Join-Path $PSScriptRoot 'new-ota-channel-feed.ps1') @feedParams)

if (-not $isWebDistribution) {
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
        '-NoLogo', '-NoProfile', '-NonInteractive',
        '-File', (Join-Path $PSScriptRoot 'release-metadata.ps1'),
        '-RepoRoot', $RepoRoot,
        '-ArtifactsRoot', $Artifacts,
        '-Version', $Version,
        '-Channel', $Channel)
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', (Join-Path $PSScriptRoot 'release-notes.ps1'), '-RepoRoot', $RepoRoot, '-ArtifactsRoot', $Artifacts)
}

if ($PortableOnly) {
    Write-Host "Portable package ready at $PublishRoot"
    Write-Host $ZipPath
    return
}

$innoCompiler = Find-InnoCompiler
if ($innoCompiler) {
    $releaseVersion = $Version

    $setupBaseName = if ($isWebDistribution) {
        "MyPowerTools-Web-Setup-$releaseVersion-win-x64"
    } else {
        "MyPowerTools-Setup-$releaseVersion-win-x64"
    }
    $setupPath = Join-Path $Artifacts "$setupBaseName.exe"
    $setupHashPath = "$setupPath.sha256"

    foreach ($stalePath in @($setupPath, $setupHashPath)) {
        if (Test-Path -LiteralPath $stalePath) {
            Remove-Item -LiteralPath $stalePath -Force
        }
    }

    $innoArguments = @(
        '/Qp',
        "/DMyAppVersion=$releaseVersion",
        "/DMyReleaseChannel=$Channel",
        "/O$Artifacts",
        "/F$setupBaseName",
        $InstallerScript)
    if ($isWebDistribution -and $AllowUnsigned) {
        $innoArguments = @('/DMyAllowUnsigned=1') + $innoArguments
    }
    Invoke-Native -FilePath $innoCompiler -ArgumentList $innoArguments

    if (-not (Test-Path -LiteralPath $setupPath -PathType Leaf)) {
        throw "Inno Setup completed without producing $setupPath"
    }

    $setupHash = (Get-FileHash -LiteralPath $setupPath -Algorithm SHA256).Hash
    "$setupHash  $([System.IO.Path]::GetFileName($setupPath))" |
        Set-Content -LiteralPath $setupHashPath -Encoding ASCII
    Write-Host $setupPath
    Write-Host $setupHashPath
} else {
    Write-Warning 'Inno Setup compiler was not found. The portable ZIP was generated; Setup.exe was skipped.'
}

$sourceArchivePath = $null
if (-not $isWebDistribution -and (Test-Path -LiteralPath (Join-Path $RepoRoot '.git'))) {
    $sourceArchivePath = Join-Path $Artifacts ("MyPowerTools-Source-{0}.zip" -f (Get-Date -Format 'yyyyMMdd'))
    Invoke-Native -FilePath 'pwsh.exe' -ArgumentList @(
        '-NoLogo',
        '-NoProfile',
        '-NonInteractive',
        '-File',
        (Join-Path $PSScriptRoot 'create-source-bundle.ps1'),
        '-RepoRoot',
        $RepoRoot,
        '-ArchivePath',
        $sourceArchivePath)
    Write-Sha256File -Path $sourceArchivePath
} elseif (-not $isWebDistribution) {
    Write-Warning 'Git metadata is absent; binary publishing completed and source archive refresh was skipped.'
}

Write-Host $ZipPath
if ($sourceArchivePath) {
    Write-Host $sourceArchivePath
}
