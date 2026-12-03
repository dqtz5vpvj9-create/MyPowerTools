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
        '/XF', '*.pdb', 'dev-update.manifest.json', 'unins*.*', '*.iss', '*.issig')
    if (!$IncludeRuntimes) {
        $copyArgs += '/XD'
        foreach ($relative in 'Runtime\dotnet', 'Runtimes\Doubao', 'Runtimes\SmartBird', 'Runtimes\Python312') {
            $copyArgs += Join-Path $LayoutDir $relative
        }
    }
    & robocopy @copyArgs | Out-Host
    if ($LASTEXITCODE -ge 8) { throw "Staging layout failed (robocopy $LASTEXITCODE)." }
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
