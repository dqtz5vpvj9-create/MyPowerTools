<#
.SYNOPSIS
    Builds, signs and packages the MyPowerTools macOS application and its OTA feed.

.DESCRIPTION
    publish-macos-base.ps1 builds the application layout. This wrapper adds the CLI and OTA
    scripts before the final code-signing pass, emits the post-signing file manifest, creates the
    osx-arm64 or osx-x64 archive, and publishes a platform-specific signed channel feed.
#>
[CmdletBinding()]
param(
    [ValidateSet('arm64', 'x64')]
    [string]$Architecture = 'arm64',
    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',
    [ValidateSet('Standard', 'Extreme')]
    [string]$MemoryMode = 'Standard',
    [string]$Version = '',
    [string]$OutputRoot = '',
    [string]$CodeSignIdentity = '-',
    [ValidateSet('stable', 'nightly', 'local')]
    [string]$Channel = 'local',
    [string]$SigningKeyPath = '',
    [string]$SigningKeyBase64 = '',
    [switch]$AllowUnsigned,
    [switch]$NativeRunner,
    [switch]$SkipNativeBuild,
    [switch]$SkipCodeSign
)

$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'MacPrivateRuntime.ps1')
$ProgressPreference = 'SilentlyContinue'
$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$artifactsRoot = [IO.Path]::GetFullPath((Join-Path $repoRoot 'artifacts'))
$runtimeIdentifier = "osx-$Architecture"
if ([string]::IsNullOrWhiteSpace($OutputRoot)) {
    $OutputRoot = Join-Path $artifactsRoot "publish/macos-$Architecture"
}
$OutputRoot = [IO.Path]::GetFullPath($OutputRoot)
$appBundle = Join-Path $OutputRoot 'MyPowerTools.app'
$contentsRoot = Join-Path $appBundle 'Contents'
$macRoot = Join-Path $contentsRoot 'MacOS'
$resourcesRoot = Join-Path $contentsRoot 'Resources'
$helpersRoot = Join-Path $macRoot 'Helpers'
$releaseRoot = Join-Path $artifactsRoot 'release'

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string[]]$ArgumentList,
        [Parameter(Mandatory = $true)][string]$Activity
    )

    & $FilePath @ArgumentList
    # macOS can transiently reject a just-written runtime file while inspecting it.
    # Retry only codesign; all other build failures remain immediate failures.
    if ($FilePath -eq '/usr/bin/codesign') {
        for ($attempt = 1; $LASTEXITCODE -ne 0 -and $attempt -lt 3; $attempt++) {
            Start-Sleep -Milliseconds 250
            & $FilePath @ArgumentList
        }
    }
    if ($LASTEXITCODE -ne 0) {
        throw "$Activity failed with exit code $LASTEXITCODE"
    }
}

function Copy-RequiredFile {
    param(
        [Parameter(Mandatory = $true)][string]$Source,
        [Parameter(Mandatory = $true)][string]$Destination
    )

    if (-not (Test-Path -LiteralPath $Source -PathType Leaf)) {
        throw "Required macOS package file is missing: $Source"
    }
    New-Item -ItemType Directory -Path (Split-Path -Parent $Destination) -Force | Out-Null
    Copy-Item -LiteralPath $Source -Destination $Destination -Force
}

function Set-BundleVersion {
    param(
        [Parameter(Mandatory = $true)][string]$BundlePath,
        [Parameter(Mandatory = $true)][string]$ProductVersion
    )

    $plistPath = Join-Path $BundlePath 'Contents/Info.plist'
    if (-not (Test-Path -LiteralPath $plistPath -PathType Leaf)) {
        throw "Bundle Info.plist is missing: $plistPath"
    }
    $text = Get-Content -LiteralPath $plistPath -Raw
    foreach ($versionKey in @('CFBundleShortVersionString', 'CFBundleVersion')) {
        $pattern = "(<key>$versionKey</key>\s*<string>)[^<]*(</string>)"
        $text = [regex]::Replace($text, $pattern, ('${1}' + $ProductVersion + '${2}'))
    }
    if ($text -notmatch "<string>$([regex]::Escape($ProductVersion))</string>") {
        throw "Could not stamp version $ProductVersion into $plistPath"
    }
    [IO.File]::WriteAllText($plistPath, $text, [Text.UTF8Encoding]::new($false))
}

function Get-SignableFiles {
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [string]$ExcludePrefix = ''
    )

    return @(Get-ChildItem -LiteralPath $Root -Recurse -File | Where-Object {
        -not $_.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -and
        ($ExcludePrefix.Length -eq 0 -or
            -not $_.FullName.StartsWith($ExcludePrefix, [StringComparison]::Ordinal))
    })
}

function Invoke-CodeSignPasses {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyCollection()][System.IO.FileInfo[]]$Files,
        [Parameter(Mandatory = $true)][string]$Identity,
        [Parameter(Mandatory = $true)][string]$EntitlementsPath
    )

    foreach ($candidate in ($Files | Sort-Object { $_.FullName.Split([System.IO.Path]::DirectorySeparatorChar).Count } -Descending)) {
        $fileDescription = (& /usr/bin/file '-b' $candidate.FullName 2>$null) -join ' '
        if ($fileDescription.Contains('Mach-O', [StringComparison]::Ordinal)) {
            continue
        }
        Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList @(
            '--force', '--sign', $Identity, '--timestamp=none', $candidate.FullName
        ) -Activity "codesign data file $($candidate.FullName)"
    }

    foreach ($candidate in ($Files | Sort-Object { $_.FullName.Split([System.IO.Path]::DirectorySeparatorChar).Count } -Descending)) {
        $fileDescription = (& /usr/bin/file '-b' $candidate.FullName 2>$null) -join ' '
        if (-not $fileDescription.Contains('Mach-O', [StringComparison]::Ordinal)) {
            continue
        }

        & /usr/bin/codesign '--remove-signature' $candidate.FullName 2>$null
        $global:LASTEXITCODE = 0
        $signArguments = @('--force', '--sign', $Identity, '--timestamp=none')
        if (-not $fileDescription.Contains('shared library', [StringComparison]::OrdinalIgnoreCase)) {
            $signArguments += @('--options', 'runtime', '--entitlements', $EntitlementsPath)
        }
        $signArguments += $candidate.FullName
        Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList $signArguments -Activity "codesign $($candidate.FullName)"
    }
}

function Invoke-NativeLibrarySign {
    <#
      codesign validates sibling nested code when it signs a file inside a bundle, so signing an
      apphost while libMptMacNative.dylib next to it is still unsigned fails outright:

        MyPowerTools: code object is not signed at all
        In subcomponent: .../Contents/MacOS/libMptMacNative.dylib

      The two sit at equal path depth, where the depth-descending sort in Invoke-CodeSignPasses
      leaves their relative order undefined - arm64 happened to draw a working order and Intel did
      not. Signing the library first makes it deterministic. Get-SignableFiles also refuses to walk
      through symbolic links, and a helper reaches its executable directory through the
      compatibility links under Contents/MacOS/<Host>/, so this reaches the file by resolved path.
    #>
    param(
        [Parameter(Mandatory = $true)][string]$ExecutableRoot,
        [Parameter(Mandatory = $true)][string]$Identity
    )

    $nativeLibrary = Join-Path $ExecutableRoot 'libMptMacNative.dylib'
    if (-not (Test-Path -LiteralPath $nativeLibrary -PathType Leaf)) {
        return
    }

    $resolved = (Resolve-Path -LiteralPath $nativeLibrary).ProviderPath
    & /usr/bin/codesign '--remove-signature' $resolved 2>$null
    $global:LASTEXITCODE = 0
    Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList @(
        '--force', '--sign', $Identity, '--timestamp=none', $resolved
    ) -Activity "codesign $resolved"
}

function Sign-AppBundle {
    param(
        [Parameter(Mandatory = $true)][string]$BundlePath,
        [Parameter(Mandatory = $true)][string]$Identity
    )

    $entitlements = Join-Path $repoRoot 'packaging/macos/MyPowerTools.entitlements'
    if (-not (Test-Path -LiteralPath $entitlements -PathType Leaf)) {
        throw "macOS entitlements file is missing: $entitlements"
    }

    Get-ChildItem -LiteralPath $BundlePath -Recurse -File -Filter '*.dll' |
        ForEach-Object {
            $mode = [System.IO.File]::GetUnixFileMode($_.FullName)
            $executeBits = [System.IO.UnixFileMode]::UserExecute -bor [System.IO.UnixFileMode]::GroupExecute -bor [System.IO.UnixFileMode]::OtherExecute
            [System.IO.File]::SetUnixFileMode($_.FullName, ($mode -band (-bnot $executeBits)))
        }

    $helperBundles = @(
        Get-ChildItem -LiteralPath $helpersRoot -Directory -Filter '*.app' -ErrorAction SilentlyContinue |
            Sort-Object Name
    )
    foreach ($helperBundle in $helperBundles) {
        Invoke-NativeLibrarySign -ExecutableRoot (Join-Path $helperBundle.FullName 'Contents/MacOS') -Identity $Identity

        Invoke-CodeSignPasses `
            -Files (Get-SignableFiles -Root $helperBundle.FullName) `
            -Identity $Identity `
            -EntitlementsPath $entitlements
        Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList @(
            '--force', '--sign', $Identity,
            '--options', 'runtime',
            '--entitlements', $entitlements,
            '--timestamp=none',
            $helperBundle.FullName
        ) -Activity "codesign $($helperBundle.Name)"
    }

    if ($MemoryMode -eq 'Extreme') {
        $nativeRuntime = Get-SignableFiles -Root (Join-Path $resourcesRoot 'dotnet-runtime') |
            Where-Object { $_.Extension -eq '.dylib' -or $_.Name -eq 'createdump' }
        Invoke-CodeSignPasses -Files @($nativeRuntime) -Identity $Identity -EntitlementsPath $entitlements
    }
    Invoke-NativeLibrarySign -ExecutableRoot $macRoot -Identity $Identity
    Invoke-CodeSignPasses `
        -Files (Get-SignableFiles `
            -Root $macRoot `
            -ExcludePrefix ($helpersRoot + [IO.Path]::DirectorySeparatorChar)) `
        -Identity $Identity `
        -EntitlementsPath $entitlements
    Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList @(
        '--force', '--sign', $Identity,
        '--options', 'runtime',
        '--entitlements', $entitlements,
        '--timestamp=none',
        $BundlePath
    ) -Activity 'codesign MyPowerTools.app'
    Invoke-Native -FilePath '/usr/bin/codesign' -ArgumentList @(
        '--verify', '--deep', '--strict', $BundlePath
    ) -Activity 'codesign verification'
}

$baseScript = Join-Path $PSScriptRoot 'publish-macos-base.ps1'
if (-not (Test-Path -LiteralPath $baseScript -PathType Leaf)) {
    throw "Base macOS publisher is missing: $baseScript"
}
if ($NativeRunner -and $Channel -ne 'local') {
    throw 'The NativeAOT Runner is currently limited to local builds.'
}
$baseParameters = @{
    NativeRunner = $NativeRunner
    Architecture = $Architecture
    MemoryMode = $MemoryMode
    Configuration = $Configuration
    OutputRoot = $OutputRoot
    CodeSignIdentity = $CodeSignIdentity
    SkipCodeSign = $true
    SkipArchive = $true
}
if ($SkipNativeBuild) {
    $baseParameters.SkipNativeBuild = $true
}
& $baseScript @baseParameters
if (-not (Test-Path -LiteralPath (Join-Path $appBundle 'Contents/Info.plist') -PathType Leaf)) {
    throw "Base macOS publisher did not create a valid app bundle: $appBundle"
}

$productVersion = $Version
if ([string]::IsNullOrWhiteSpace($productVersion)) {
    $versionInfo = & (Join-Path $PSScriptRoot 'get-product-version.ps1') `
        -RepoRoot $repoRoot `
        -PreferGitTag | ConvertFrom-Json
    $productVersion = [string]$versionInfo.version
}
if ($productVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') {
    throw "The macOS release version is invalid: '$productVersion'."
}
Set-BundleVersion -BundlePath $appBundle -ProductVersion $productVersion
foreach ($helperBundle in @(Get-ChildItem -LiteralPath $helpersRoot -Directory -Filter '*.app')) {
    Set-BundleVersion -BundlePath $helperBundle.FullName -ProductVersion $productVersion
}

$cliOutput = Join-Path $macRoot 'Cli'
if (Test-Path -LiteralPath $cliOutput) {
    Remove-Item -LiteralPath $cliOutput -Recurse -Force
}
$runtimeStage = Join-Path $artifactsRoot "macos-stage/$runtimeIdentifier/PrivateRuntime"
$cliArguments = @(
    'publish',
    (Join-Path $repoRoot 'src/MyPowerTools.Cli/MyPowerTools.Cli.csproj'),
    '--configuration', $Configuration,
    '--runtime', $runtimeIdentifier,
    '--output', $cliOutput,
    '--nologo',
    '-p:PublishSingleFile=false',
    '-p:DebugType=None',
    '-p:DebugSymbols=false'
) + (Get-MacPublishArguments -Mode $MemoryMode -Stage $runtimeStage -MacRoot $macRoot -ExecutableDirectory $cliOutput)
Invoke-Native -FilePath 'dotnet' -ArgumentList $cliArguments -Activity 'publish macOS CLI'
Set-MacMemoryProfile -Directory $cliOutput -Mode $MemoryMode

$scriptsDestination = Join-Path $resourcesRoot 'scripts'
New-Item -ItemType Directory -Path $scriptsDestination -Force | Out-Null
$scriptMap = [ordered]@{
    'ota-update-macos.ps1' = 'ota-update.ps1'
    'ota-apply-macos.ps1' = 'ota-apply-macos.ps1'
    'install-macos.ps1' = 'install-macos.ps1'
    'install-macos-base.ps1' = 'install-macos-base.ps1'
    'uninstall-macos.ps1' = 'uninstall-macos.ps1'
    'new-ota-file-manifest.ps1' = 'new-ota-file-manifest.ps1'
    'ed25519.cs' = 'ed25519.cs'
}
foreach ($entry in $scriptMap.GetEnumerator()) {
    Copy-RequiredFile `
        -Source (Join-Path $PSScriptRoot $entry.Key) `
        -Destination (Join-Path $scriptsDestination $entry.Value)
}

$publicKeySource = Join-Path $repoRoot 'ota-history/ota-signing-public-key.txt'
$bundledPublicKey = Join-Path $resourcesRoot 'ota-signing-public-key.txt'
Copy-RequiredFile -Source $publicKeySource -Destination $bundledPublicKey

if ($IsMacOS) {
    $cliExecutable = Join-Path $cliOutput 'MyPowerTools.Cli'
    if (Test-Path -LiteralPath $cliExecutable -PathType Leaf) {
        Invoke-Native -FilePath '/bin/chmod' -ArgumentList @('+x', $cliExecutable) -Activity 'chmod macOS CLI'
    }
}

if (-not $SkipCodeSign) {
    if (-not $IsMacOS) {
        throw 'codesign requires macOS. Use -SkipCodeSign for managed cross-publish validation.'
    }
    Sign-AppBundle -BundlePath $appBundle -Identity $CodeSignIdentity
}

if ($MemoryMode -eq 'Extreme') {
    & (Join-Path $PSScriptRoot 'verify-macos-memory-profile.ps1') -AppBundle $appBundle -Architecture $Architecture `
        -RequireNativeHelpers:($IsMacOS -and -not $SkipNativeBuild) -RequireNativeRunner:$NativeRunner
    if ($NativeRunner) {
        # A fresh install never reads the cursor dictionary. Exercise an upgrade
        # on the actual native executable before allowing the local build through.
        $state = [IO.Directory]::CreateTempSubdirectory('mpt-native-check-')
        try {
            $events = Join-Path $state.FullName 'state/module-events'
            New-Item -ItemType Directory -Path $events -Force | Out-Null
            '{"paste-image":18446744073709551614}' | Set-Content -LiteralPath (Join-Path $events 'cursors.json') -Encoding utf8NoBOM
            $runner = Join-Path $macRoot 'Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner'
            Invoke-Native -FilePath $runner -ArgumentList @(
                '--once', '--instance-name', $state.Name, '--data-root', $state.FullName,
                '--default-enabled-module', 'paste-image'
            ) -Activity 'verify native Runner against existing event cursors'
        } finally {
            $state.Delete($true)
        }
    }
    if ($IsMacOS -and -not $SkipNativeBuild) {
        $probe = Join-Path $repoRoot 'tests/macos/AndroidHostProbe/AndroidHostProbe.csproj'
        $hostExecutable = Join-Path $macRoot "modules/android-tools-suite/macos/$Architecture/MPTAndroidTools.Runtime"
        $machine = (& /usr/bin/uname -m).Trim()
        if (($machine -eq 'arm64' -and $Architecture -eq 'arm64') -or
            ($machine -eq 'x86_64' -and $Architecture -eq 'x64')) {
            Invoke-Native -FilePath 'dotnet' -ArgumentList @(
                'run', '--project', $probe, '--configuration', 'Release', '--', $hostExecutable
            ) -Activity 'verify bundled Android module discovery, settings, events and lifecycle'
            if (-not $SkipCodeSign) {
                # The service uses reflection for its JSON contracts. Require a complete
                # signed pull, history, manual refresh and recovery on the shipped worker.
                # Isolate the fixture's data root and short Unix sockets in a child shell.
                $previousTmp = $env:TMPDIR
                try {
                    $env:TMPDIR = '/tmp/'
                    Invoke-Native -FilePath 'pwsh' -ArgumentList @(
                        '-NoLogo', '-NoProfile', '-NonInteractive', '-File',
                        (Join-Path $PSScriptRoot 'verify-remote-notifications-macos-production.ps1'),
                        '-AppBundle', $appBundle
                    ) -Activity 'verify published notification delivery, history and service supervision'
                } finally {
                    $env:TMPDIR = $previousTmp
                }
            }
        }
    }
}

New-Item -ItemType Directory -Path $releaseRoot -Force | Out-Null
$manifestPath = Join-Path $releaseRoot "MyPowerTools-$runtimeIdentifier.manifest.json"
$manifestScript = Join-Path $PSScriptRoot 'new-ota-file-manifest.ps1'
[void](& $manifestScript `
    -Root $appBundle `
    -OutputPath $manifestPath `
    -Version $productVersion)

$zipName = "MyPowerTools-$runtimeIdentifier.zip"
$zipPath = Join-Path $releaseRoot $zipName
Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
if ($IsMacOS) {
    Invoke-Native -FilePath '/usr/bin/ditto' -ArgumentList @(
        '-c', '-k', '--keepParent', $appBundle, $zipPath
    ) -Activity 'create macOS release archive'
}
else {
    Compress-Archive -Path $appBundle -DestinationPath $zipPath -CompressionLevel Optimal
}
$zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
"$zipHash  $zipName" | Set-Content -LiteralPath "$zipPath.sha256" -Encoding ASCII

# Keep the historical archive aliases until the release workflow is updated everywhere. The OTA
# feed always names the canonical RID asset above.
$legacyZipName = "MyPowerTools-macos-$Architecture.zip"
$legacyZipPath = Join-Path $releaseRoot $legacyZipName
Copy-Item -LiteralPath $zipPath -Destination $legacyZipPath -Force
"$zipHash  $legacyZipName" | Set-Content -LiteralPath "$legacyZipPath.sha256" -Encoding ASCII

$feedPath = Join-Path $releaseRoot "channel-$Channel-$runtimeIdentifier.json"
$feedParameters = @{
    Version = $productVersion
    Channel = $Channel
    FullZipPath = $zipPath
    FullManifestPath = $manifestPath
    DeltaPackages = @()
    OutputPath = $feedPath
    FullAssetName = $zipName
    PublicKeyOutputPath = Join-Path $releaseRoot "ota-signing-public-key-$Channel-$runtimeIdentifier.txt"
}
if (-not [string]::IsNullOrWhiteSpace($SigningKeyPath)) {
    $feedParameters.SigningKeyPath = $SigningKeyPath
}
if (-not [string]::IsNullOrWhiteSpace($SigningKeyBase64)) {
    $feedParameters.SigningKeyBase64 = $SigningKeyBase64
}
if ([string]::IsNullOrWhiteSpace($SigningKeyPath) -and
    [string]::IsNullOrWhiteSpace($SigningKeyBase64)) {
    if ($Channel -eq 'stable' -and -not $AllowUnsigned) {
        throw 'Stable macOS OTA feeds require a signing key. Pass -AllowUnsigned only for local validation.'
    }
    $feedParameters.AllowUnsigned = $true
}
elseif ($AllowUnsigned) {
    $feedParameters.AllowUnsigned = $true
}

$feedResult = & (Join-Path $PSScriptRoot 'new-ota-channel-feed.ps1') @feedParameters |
    ConvertFrom-Json
if ([bool]$feedResult.Signed) {
    $bundledKey = (Get-Content -LiteralPath $bundledPublicKey -Raw).Trim()
    $generatedKey = (Get-Content -LiteralPath $feedResult.PublicKeyPath -Raw).Trim()
    if ($bundledKey -ne $generatedKey) {
        throw 'The macOS feed signing key does not match the public key sealed into the app bundle.'
    }
}

[ordered]@{
    appBundle = $appBundle
    memoryMode = $MemoryMode
    runtimeIdentifier = $runtimeIdentifier
    version = $productVersion
    channel = $Channel
    archive = $zipPath
    archiveSha256 = $zipHash
    legacyArchive = $legacyZipPath
    manifest = $manifestPath
    feed = $feedResult.FeedPath
    signature = $feedResult.SignaturePath
    signed = [bool]$feedResult.Signed
} | ConvertTo-Json -Depth 5
