#Requires -Version 7.0
# Optional personal offline cache. Never include third-party AudioRelay or
# its runtimes in a MyPowerTools release, run an external installer, set up a
# driver, or launch an audio session. Keep an existing installation intact.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$RepoRoot,
    [switch]$CheckOnly
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$cache = Join-Path $RepoRoot 'artifacts\runtime-cache\AudioRelay-0.27.5\app'
$parent = Join-Path $env:LOCALAPPDATA 'Programs'
$dest = Join-Path $parent 'AudioRelay'
foreach ($dir in @($dest, (Join-Path $env:ProgramFiles 'AudioRelay'), (Join-Path ${env:ProgramFiles(x86)} 'AudioRelay'))) {
    if ([IO.File]::Exists((Join-Path $dir 'AudioRelay.exe'))) {
        Write-Host 'Using existing personal AudioRelay application.'
        return
    }
}
if (![IO.Directory]::Exists($cache) -or (Test-Path -LiteralPath $dest)) { return }
function Assert-PlainDirectory([string]$Path) {
    $item = Get-Item -LiteralPath $Path -Force
    if (!$item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        $item.FullName -ne [IO.Path]::GetFullPath($Path)) {throw "Unexpected offline client directory $Path"}
}
# Files extracted verbatim from the signed Windows installer for local use.
# SHA-256 of the original installer is EF4B2398D492A12EE25D25917B725294523B97BB6E532BED1A3E5FF020D6368F.
# Entries are relative paths with forward slashes, space, lower-case SHA-256,
# sorted ordinal and joined with LF. No external paths or driver helpers.
function Read-VerifiedAudioFiles([string]$Base) {
    Assert-PlainDirectory $Base
    $pending = [Collections.Generic.Stack[string]]::new()
    $pending.Push($Base)
    $entries = [Collections.Generic.List[string]]::new()
    $names = [Collections.Generic.List[string]]::new()
    $count = 0
    while ($pending.Count -gt 0) {
        $folder = $pending.Pop()
        foreach ($item in Get-ChildItem -LiteralPath $folder -Force) {
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or ++$count -gt 700) {
                throw 'Unexpected audio cache entry'
            }
            if ($item.PSIsContainer) { $pending.Push($item.FullName); continue }
            $relative = [IO.Path]::GetRelativePath($Base,$item.FullName).Replace('\','/')
            $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
            $entries.Add("$relative $hash")
            $names.Add($relative)
        }
    }
    $entries.Sort([StringComparer]::Ordinal)
    $bytes = [Text.Encoding]::UTF8.GetBytes([string]::Join([char]10,$entries.ToArray()))
    $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($bytes))
    if ($hash -ne '04A526870CFBF7108DCB32B77EB619BF6E2CF15004F3B7703BE0B41ECC20EDDF' -or $entries.Count -ne 329) {
        throw 'AudioRelay personal cache failed verification'
    }
    $names.ToArray()
}
Assert-PlainDirectory $parent
$files = @(Read-VerifiedAudioFiles $cache)
if ($CheckOnly) { Write-Host "Verified $($files.Count) personal audio application files."; return }
$stage = Join-Path $parent ('AudioRelay.staging-' + [Guid]::NewGuid().ToString('N'))
[void][IO.Directory]::CreateDirectory($stage)
Assert-PlainDirectory $stage
foreach ($file in $files) {
    $copy = Join-Path $stage $file
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($copy))
    [IO.File]::Copy((Join-Path $cache $file),$copy,$false)
}
$null = Read-VerifiedAudioFiles $stage
[IO.Directory]::Move($stage,$dest)
Write-Host 'Personal AudioRelay application available in the current profile.'
