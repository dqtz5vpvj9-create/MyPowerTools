#Requires -Version 7.0
# Only used by the public development installer. A full Setup carries this
# payload itself. A local update can reuse a complete offline SDK.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$AppRoot,
    [Parameter(Mandatory)][string]$RepoRoot,
    [switch]$CheckOnly
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
function Assert-PlainPath([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint -or
        $item.FullName -ne [IO.Path]::GetFullPath($Path)) { throw "Invalid tool source $Path" }
}
$AppRoot = [IO.Path]::GetFullPath($AppRoot)
Assert-PlainPath $AppRoot
$tools = Join-Path $AppRoot 'Tools'
$dest = Join-Path $tools 'AndroidPlatformTools'
$names = @('adb.exe','AdbWinApi.dll','AdbWinUsbApi.dll','libwinpthread-1.dll','NOTICE.txt')
function Test-PlatformSet([string]$Base) {
    if (![IO.Directory]::Exists($Base)) { return $false }
    Assert-PlainPath $Base
    foreach ($name in $names) {
        $file = Join-Path $Base $name
        if (![IO.File]::Exists($file)) { return $false }
        Assert-PlainPath $file
        if ((Get-Item -LiteralPath $file).Length -lt 1) { return $false }
    }
    return $true
}
if (Test-Path -LiteralPath $tools) { Assert-PlainPath $tools }
if (Test-PlatformSet $dest) {
    Write-Host 'Verified installed Android platform tools.'
    return
}
$choices = @(
    (Join-Path $RepoRoot 'artifacts\android-platform-tools')
    foreach ($sdk in @($env:ANDROID_SDK_ROOT, $env:ANDROID_HOME, (Join-Path $env:LOCALAPPDATA 'Android\Sdk'),'D:\AndroidSDK')) {
        if ($sdk -and [IO.Path]::IsPathFullyQualified($sdk)) { Join-Path $sdk 'platform-tools' }
    }
)
$source = $choices | Where-Object { Test-PlatformSet $_ } | Select-Object -First 1
if (!$source) { throw 'An offline Android platform tools payload is required for this build.' }
if (Test-Path -LiteralPath $dest) {
    # Only a missing, byte-identical part of the same SDK can be filled in.
    # Do not mix a partial SDK with another version or update a running ADB.
    Assert-PlainPath $dest
    foreach ($file in Get-ChildItem -LiteralPath $dest -Force) {
        if ($file.Name -notin $names -or $file.PSIsContainer) { throw 'Unexpected existing SDK file' }
        Assert-PlainPath $file.FullName
        if ((Get-FileHash -LiteralPath $file.FullName).Hash -ne
            (Get-FileHash -LiteralPath (Join-Path $source $file.Name)).Hash) { throw 'Conflicting SDK versions' }
    }
}
if ($CheckOnly) {
    Write-Host 'Verified offline Android platform tools.'
    return
}
[void][IO.Directory]::CreateDirectory($tools)
Assert-PlainPath $tools
$tmp = Join-Path $tools ('platform-staging-' + [guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($tmp)
Assert-PlainPath $tmp
try {
    foreach ($name in $names) {
        $file = Join-Path $source $name
        $copy = Join-Path $tmp $name
        [IO.File]::Copy($file,$copy,$false)
        if ((Get-FileHash -LiteralPath $file).Hash -ne (Get-FileHash -LiteralPath $copy).Hash) {
            throw "Invalid Android tool copy $name"
        }
    }
    if (![IO.Directory]::Exists($dest)) { [IO.Directory]::Move($tmp,$dest) }
    else {
        Assert-PlainPath $dest
        foreach ($name in $names) {
            $file = Join-Path $dest $name
            if (![IO.File]::Exists($file)) { [IO.File]::Move((Join-Path $tmp $name),$file) }
        }
    }
    if (!(Test-PlatformSet $dest)) { throw 'Android tools did not pass verification' }
    Write-Host 'Installed verified offline Android platform tools.'
} finally {
    if ([IO.Directory]::Exists($tmp)) {
        Assert-PlainPath $tmp
        foreach ($name in $names) { [IO.File]::Delete((Join-Path $tmp $name)) }
        [IO.Directory]::Delete($tmp,$false)
    }
}
