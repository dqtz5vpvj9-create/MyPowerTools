<#
.SYNOPSIS
    Give a verified, staged local development build a stable signing identity.
    Signs only the app bundles. Keep existing signatures of sealed resources.
    Run before install-macos.ps1. Do not distribute the prior archive or feed.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidatePattern('^[0-9a-fA-F]{40}$')][string]$Identity,
    [ValidateSet('arm64', 'x64')][string]$Architecture = 'arm64'
)
$ErrorActionPreference = 'Stop'
if (-not $IsMacOS) { throw 'Local code signing requires macOS.' }
$root = Split-Path -Parent $PSScriptRoot
$app = Join-Path $root "artifacts/publish/macos-$Architecture/MyPowerTools.app"
$helpers = Join-Path $app 'Contents/MacOS/Helpers'
$entitlements = Join-Path $root 'packaging/macos/MyPowerTools.entitlements'
$signer = '/usr/bin/codesign'
$identities = & /usr/bin/security find-identity -v -p codesigning
if ($LASTEXITCODE -ne 0 -or -not ($identities -match " $Identity ")) {
    throw 'Select a valid local code signing identity.'
}
& $signer --verify --deep --strict $app
if ($LASTEXITCODE -ne 0) { throw 'Expected a verified local candidate.' }
$bundles = @(Get-ChildItem -LiteralPath $helpers -Directory -Filter '*.app') + @(Get-Item -LiteralPath $app)
foreach ($bundle in $bundles) {
    if ($bundle.LinkType) { throw "Refusing to sign a linked bundle: $bundle" }
    & $signer --force --sign $Identity --options runtime --timestamp=none --entitlements $entitlements $bundle.FullName
    if ($LASTEXITCODE -ne 0) { throw "Local signing failed for $($bundle.Name)." }
}
& $signer --verify --deep --strict $app
if ($LASTEXITCODE -ne 0) { throw 'Local app signature verification failed.' }
Write-Host "Local bundle and $($bundles.Count - 1) helpers signed and verified."
