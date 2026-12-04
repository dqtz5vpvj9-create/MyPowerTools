#requires -Version 7.0
<#
.SYNOPSIS
  Pack the Windows layout for Velopack and optionally upload a GitHub release.
.PARAMETER RebuildLayout
  Build and use the Full publisher's canonical win-x64 layout. A missing input
  layout also selects this build path.
.PARAMETER PreviousReleasesDir
  Seed the output with earlier full packages and the selected channel index.
.PARAMETER PublishRelease
  Publish the GitHub release immediately. UploadGitHub alone creates a draft.
.EXAMPLE
  ./scripts/publish-windows-velopack.ps1 -Channel win-nightly -DownloadPreviousFromGitHub -UploadGitHub
#>
[CmdletBinding()]
param(
    [string]$Version = '',
    [ValidateSet('win', 'win-nightly')][string]$Channel = 'win',
    [string]$LayoutDir = '',
    [string]$OutputDir = '',
    [switch]$RebuildLayout,
    [switch]$IncludeRuntimes,
    [string]$PreviousReleasesDir = '',
    [switch]$DownloadPreviousFromGitHub,
    [switch]$UploadGitHub,
    [string]$GitHubTag = '',
    [switch]$PublishRelease
)

$ErrorActionPreference = 'Stop'
# Robocopy uses positive exit codes for successful copies.
$PSNativeCommandUseErrorActionPreference = $false
$repoRoot = Split-Path -Parent $PSScriptRoot
$releaseRoot = Join-Path $repoRoot 'artifacts\release'
$defaultLayout = Join-Path $releaseRoot 'win-x64'
$stageDir = Join-Path $releaseRoot 'velopack-stage'
if (!$LayoutDir) { $LayoutDir = $defaultLayout }
if (!$OutputDir) { $OutputDir = Join-Path $releaseRoot 'velopack' }
$LayoutDir = [IO.Path]::GetFullPath($LayoutDir, $PWD.Path)
$OutputDir = [IO.Path]::GetFullPath($OutputDir, $PWD.Path)

function Assert-SeparateDirectories([string]$First, [string]$Second) {
    $a = $First.TrimEnd('\', '/') + '\'
    $b = $Second.TrimEnd('\', '/') + '\'
    if ($a.StartsWith($b, 'OrdinalIgnoreCase') -or $b.StartsWith($a, 'OrdinalIgnoreCase')) {
        throw "Packaging directories overlap: $First and $Second"
    }
}

if (($GitHubTag -or $PublishRelease) -and !$UploadGitHub) {
    throw 'GitHubTag and PublishRelease require UploadGitHub.'
}
if (!$Version) {
    $Version = ((& (Join-Path $PSScriptRoot 'get-product-version.ps1')) | ConvertFrom-Json).version
}
$buildLayout = $RebuildLayout -or !(Test-Path -LiteralPath $LayoutDir -PathType Container)
if ($buildLayout) { $LayoutDir = $defaultLayout }
Assert-SeparateDirectories $stageDir $LayoutDir
Assert-SeparateDirectories $stageDir $OutputDir
Assert-SeparateDirectories $LayoutDir $OutputDir
if ($PreviousReleasesDir) {
    $PreviousReleasesDir = (Get-Item -LiteralPath $PreviousReleasesDir).FullName
    if (!(Test-Path -LiteralPath $PreviousReleasesDir -PathType Container)) { throw 'Expected a history directory.' }
    Assert-SeparateDirectories $stageDir $PreviousReleasesDir
    if ($buildLayout) { Assert-SeparateDirectories $LayoutDir $PreviousReleasesDir }
}

$toolRoot = Join-Path $env:USERPROFILE '.dotnet\tools'
$vpkDll = Join-Path $toolRoot '.store\vpk\1.2.161\vpk\1.2.161\tools\net10.0\any\vpk.dll'
$vpkPrefix = @()
if (Test-Path -LiteralPath $vpkDll -PathType Leaf) {
    $vpkCommand = 'dotnet'
    $vpkPrefix = @($vpkDll)
} else {
    $vpkCommand = Get-Command vpk -CommandType Application -All -ErrorAction SilentlyContinue |
        Where-Object Source -ne (Join-Path $toolRoot 'vpk.exe') | Select-Object -First 1 -ExpandProperty Source
    if (!$vpkCommand) { throw "Velopack 1.2.161 is required. Expected $vpkDll" }
    $toolVersion = & $vpkCommand --version
    if ($LASTEXITCODE -ne 0 -or $toolVersion -notmatch '^1\.2\.161(\+.*)?$') { throw 'Expected vpk 1.2.161.' }
}

# Both channels reuse the same staging tree. Hold it until pack and upload finish.
$mutexName = 'Local\MPT-Velopack-' + [Convert]::ToHexString(
    [Security.Cryptography.SHA256]::HashData([Text.Encoding]::UTF8.GetBytes($stageDir.ToUpperInvariant())))
$mutex = [Threading.Mutex]::new($false, $mutexName)
$locked = $false
$originalToken = $env:VPK_TOKEN
try {
    try { $locked = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $locked = $true }
    if (!$locked) { throw "Another publisher is using $stageDir" }
    if ($buildLayout) {
        Write-Host "Building layout at $LayoutDir"
        $layoutChannel = if ($Channel -eq 'win-nightly') { 'nightly' } else { 'stable' }
        & (Join-Path $PSScriptRoot 'publish-windows.ps1') -LayoutOnly -AllowUnsigned -Version $Version -Channel $layoutChannel
    }

    if (Test-Path -LiteralPath $stageDir) {
        $stage = Get-Item -LiteralPath $stageDir -Force
        if ($stage.FullName -ne [IO.Path]::GetFullPath((Join-Path $releaseRoot 'velopack-stage')) -or
            !$stage.PSIsContainer -or ($stage.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Unexpected staging directory: $stageDir"
        }
        Remove-Item -LiteralPath $stage.FullName -Recurse -Force
    }
    $copyArgs = @($LayoutDir, $stageDir, '/E', '/XJ', '/R:1', '/W:1', '/NFL', '/NDL', '/NP', '/NJH', '/NJS',
        '/XF', '*.pdb', '*.dbg', '*.xml', '*.so', '*.dylib', '*.a', 'dev-update.manifest.json', 'unins*.*', '*.iss', '*.issig')
    $excludedDirs = [Collections.Generic.List[string]]::new()
    # App\ is only a temporary launcher staging folder; root MyPowerTools.exe is the real entry point.
    $excludedDirs.Add((Join-Path $LayoutDir 'App'))
    if (!$IncludeRuntimes) {
        foreach ($relative in 'Runtime\dotnet', 'Runtimes\Doubao', 'Runtimes\SmartBird', 'Runtimes\Python312') {
            $excludedDirs.Add((Join-Path $LayoutDir $relative))
        }
    }
    if ($excludedDirs.Count -gt 0) {
        $copyArgs += '/XD'
        $copyArgs += $excludedDirs.ToArray()
    }
    & robocopy @copyArgs | Out-Host
    if ($LASTEXITCODE -ge 8) { throw "Staging layout failed (robocopy $LASTEXITCODE)." }

    # Enforce win-x64 release hygiene: strip non-Windows Avalonia/platform binaries and non-win-x64 native RIDs.
    $pruneFiles = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($name in @(
        'Avalonia.X11.dll', 'Avalonia.FreeDesktop.dll', 'Avalonia.FreeDesktop.AtSpi.dll',
        'Tmds.DBus.Protocol.dll', 'Avalonia.Native.dll', 'Avalonia.Metal.dll', 'Avalonia.Vulkan.dll',
        'Avalonia.DesignerSupport.dll', 'Avalonia.Remote.Protocol.dll',
        'MyPowerTools.Platform.Linux.dll', 'MyPowerTools.Platform.Mac.dll'
    )) { [void]$pruneFiles.Add($name) }
    $prunedNames = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($file in Get-ChildItem -LiteralPath $stageDir -Recurse -File -ErrorAction SilentlyContinue) {
        if ($pruneFiles.Contains($file.Name)) {
            [void]$prunedNames.Add($file.Name)
            Remove-Item -LiteralPath $file.FullName -Force -ErrorAction SilentlyContinue
        }
    }
    $allowedRids = @('win', 'win-x64', 'win10-x64', 'win81-x64', 'win8-x64', 'win7-x64')
    foreach ($runtimesDir in Get-ChildItem -LiteralPath $stageDir -Recurse -Directory -Filter 'runtimes' -ErrorAction SilentlyContinue) {
        # Skip the top-level product Runtimes\ folder (Python/Doubao/SmartBird); only prune .NET RID folders.
        if ([string]::Equals($runtimesDir.Parent.FullName.TrimEnd('\'), $stageDir.TrimEnd('\'), [StringComparison]::OrdinalIgnoreCase)) {
            continue
        }
        foreach ($ridDir in Get-ChildItem -LiteralPath $runtimesDir.FullName -Directory -ErrorAction SilentlyContinue) {
            if ($allowedRids -notcontains $ridDir.Name.ToLowerInvariant()) {
                foreach ($nf in Get-ChildItem -LiteralPath $ridDir.FullName -Recurse -File -ErrorAction SilentlyContinue) {
                    [void]$prunedNames.Add($nf.Name)
                }
                Remove-Item -LiteralPath $ridDir.FullName -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
    }
    if ($prunedNames.Count -gt 0) {
        foreach ($deps in Get-ChildItem -LiteralPath $stageDir -Recurse -Filter '*.deps.json' -File -ErrorAction SilentlyContinue) {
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
                                        if ($prunedNames.Contains([IO.Path]::GetFileName($ak))) {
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

    # Verify zero debug symbols or foreign native libraries survived into the package stage.
    $strayForeign = @(Get-ChildItem -LiteralPath $stageDir -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension.ToLowerInvariant() -in @('.pdb', '.so', '.dylib', '.a') })
    if ($strayForeign.Count -gt 0) {
        throw "Velopack stage hygiene failed: found $($strayForeign.Count) forbidden symbol/foreign native file(s), e.g. $($strayForeign[0].FullName)"
    }
    $stageBytes = (Get-ChildItem -LiteralPath $stageDir -Recurse -File -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
    Write-Host ("Velopack stage verified clean: {0:N2} MB uncompressed" -f ($stageBytes / 1MB))

    foreach ($file in 'MyPowerTools.exe', 'Shell\MyPowerTools.Shell.Avalonia.exe',
        'Runner\MyPowerTools.Runner.exe', 'ServiceManager\MyPowerTools.ServiceManager.exe') {
        if (!(Test-Path -LiteralPath (Join-Path $stageDir $file) -PathType Leaf)) { throw "Missing staged file: $file" }
    }
    if (!(Test-Path -LiteralPath (Join-Path $stageDir 'modules') -PathType Container)) { throw 'Missing staged modules directory.' }

    [void][IO.Directory]::CreateDirectory($OutputDir)
    if ($PreviousReleasesDir -and $PreviousReleasesDir -ne (Get-Item -LiteralPath $OutputDir).FullName) {
        Get-ChildItem -LiteralPath $PreviousReleasesDir -File |
            Where-Object { $_.Name -like 'MyPowerToolsApp-*-full.nupkg' -or $_.Name -eq "releases.$Channel.json" } |
            Copy-Item -Destination $OutputDir -Force
    }
    $githubArgs = @('github', '--repoUrl', 'https://github.com/dqtz5vpvj9-create/MyPowerTools',
        '--channel', $Channel, '--outputDir', $OutputDir)
    if ($Channel -eq 'win-nightly') { $githubArgs += '--pre' }
    if (($UploadGitHub -or $DownloadPreviousFromGitHub) -and $env:GITHUB_TOKEN) { $env:VPK_TOKEN = $env:GITHUB_TOKEN }
    if ($UploadGitHub -and !$env:VPK_TOKEN) {
        $token = & gh auth token
        if ($LASTEXITCODE -ne 0 -or !$token) { throw 'GitHub upload requires GITHUB_TOKEN or an authenticated gh session.' }
        $env:VPK_TOKEN = $token.Trim()
    }
    if ($DownloadPreviousFromGitHub) {
        $downloadLog = & $vpkCommand @vpkPrefix download @githubArgs --yes 2>&1
        $downloadExit = $LASTEXITCODE
        $downloadLog | Out-Host
        if ($downloadExit -ne 0 -and ($downloadLog -join ' ') -notmatch 'No releases (file )?found|No full / applicable release was found|No remote full releases found') {
            throw "vpk download failed ($downloadExit)."
        }
    }

    $packArgs = @('pack', '--packId', 'MyPowerToolsApp', '--packTitle', 'MyPowerTools', '--packAuthors', 'MyPowerTools',
        '--packVersion', $Version, '--packDir', $stageDir, '--mainExe', 'MyPowerTools.exe',
        '--icon', (Join-Path $repoRoot 'assets\MyPowerTools.ico'), '--channel', $Channel, '--outputDir', $OutputDir,
        '--runtime', 'win-x64', '--delta', 'BestSpeed', '--shortcuts', 'Desktop,StartMenuRoot', '--yes')
    if (!$IncludeRuntimes) { $packArgs += '--framework', 'net8-x64-desktop,net8-x64-aspnetcore' }
    $notes = Join-Path $releaseRoot 'RELEASE_NOTES.md'
    if (Test-Path -LiteralPath $notes -PathType Leaf) { $packArgs += '--releaseNotes', $notes }

    & $vpkCommand @vpkPrefix @packArgs | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "vpk pack failed ($LASTEXITCODE)." }

    # Wrap Velopack's Setup.exe with a lightweight pre-install cleaner so double-clicking
    # Setup.exe over a running multi-process install cleanly stops ServiceManager, Runner,
    # Shell, and all service units instead of failing with "Unable to remove existing directory".
    $setupFileName = if ($Channel -eq 'win') { 'MyPowerToolsApp-win-Setup.exe' } else { "MyPowerToolsApp-$Channel-Setup.exe" }
    $setupPath = Join-Path $OutputDir $setupFileName
    $wrapperIss = Join-Path $repoRoot 'installer\MyPowerTools.VelopackSetup.iss'
    $iscc = @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
        "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe"
    ) | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
    if ((Test-Path -LiteralPath $setupPath -PathType Leaf) -and (Test-Path -LiteralPath $wrapperIss -PathType Leaf)) {
        if (-not $iscc) {
            throw "Inno Setup 6 (ISCC.exe) is required to build the self-cleaning Velopack Setup wrapper."
        }
        $rawSetupPath = Join-Path $stageDir 'MyPowerToolsApp-win-Setup.raw.exe'
        Move-Item -LiteralPath $setupPath -Destination $rawSetupPath -Force
        try {
            $baseName = [IO.Path]::GetFileNameWithoutExtension($setupFileName)
            & $iscc /Q "/DMyAppVersion=$Version" "/DVelopackSetupPath=$rawSetupPath" "/DOutputDir=$OutputDir" "/DOutputBaseFilename=$baseName" $wrapperIss | Out-Host
            if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $setupPath -PathType Leaf)) {
                throw "Failed to build self-cleaning Velopack Setup wrapper (ISCC exit $LASTEXITCODE)."
            }
            Write-Host "Wrapped $setupFileName with multi-process pre-install cleaner."
        }
        finally {
            Remove-Item -LiteralPath $rawSetupPath -Force -ErrorAction SilentlyContinue
        }
    }

    # The build manifest identifies this pack's files even when history shares the directory.
    $assetsFile = Get-Item -LiteralPath (Join-Path $OutputDir "assets.$Channel.json")
    $legacyFeed = if ($Channel -eq 'win') { 'RELEASES' } else { "RELEASES-$Channel" }
    $produced = @(
        $assetsFile
        Get-Item -LiteralPath (Join-Path $OutputDir "releases.$Channel.json")
        Get-Item -LiteralPath (Join-Path $OutputDir $legacyFeed) -ErrorAction SilentlyContinue
        foreach ($entry in (Get-Content -LiteralPath $assetsFile.FullName -Raw | ConvertFrom-Json)) {
            Get-Item -LiteralPath (Join-Path $OutputDir $entry.RelativeFileName)
        }
    )
    $checksums = foreach ($artifact in $produced) {
        if ($artifact.Name -match '(-Setup\.exe|-(full|delta)\.nupkg)$') {
            $hash = (Get-FileHash -LiteralPath $artifact.FullName -Algorithm SHA256).Hash
            "$hash  $($artifact.Name)" | Set-Content -LiteralPath "$($artifact.FullName).sha256" -Encoding ascii
            Get-Item -LiteralPath "$($artifact.FullName).sha256"
        }
    }
    @($produced; $checksums) | Where-Object { $_ } | Sort-Object Name | Format-Table Name, Length -AutoSize | Out-Host

    if ($UploadGitHub) {
        if ($GitHubTag) { $githubArgs += '--tag', $GitHubTag }
        if ($PublishRelease) { $githubArgs += '--publish' }
        & $vpkCommand @vpkPrefix upload @githubArgs --yes | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "vpk upload failed ($LASTEXITCODE)." }
    }
} finally {
    $env:VPK_TOKEN = $originalToken
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
