#Requires -Version 7.0
# Local-only release requested by the operator. No network, no shared release.
[CmdletBinding()]
param([Parameter(Mandatory)][ValidatePattern('^[0-9a-f]{40}$')][string]$Commit)
Set-StrictMode -Version Latest
$ErrorActionPreference='Stop'
$root=[IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../..'))
function Read-Checkout([string[]]$Options) {
    $text = & git.exe --no-optional-locks -C $root @Options 2>&1
    if ($LASTEXITCODE -ne 0) { throw "Cannot inspect the local checkout ($LASTEXITCODE)." }
    return ($text | Out-String).Trim()
}
$top = Read-Checkout @('rev-parse','--show-toplevel')
if ([IO.Path]::GetFullPath($top) -ne $root) { throw 'Unexpected source root' }
$head = Read-Checkout @('rev-parse','--verify','HEAD^{commit}')
if ($Commit -ne $head) { throw 'The requested local release differs from HEAD.' }
$dirty = Read-Checkout @('status','--porcelain=v1','--untracked-files=normal','--ignore-submodules=none')
if ($dirty) { throw 'A local release requires a clean checkout including submodules.' }
$tree = Read-Checkout @('rev-parse','--verify','HEAD^{tree}')
if ($tree -notmatch '^[a-f0-9]{40}$') { throw 'Cannot identify the local source tree.' }
Write-Host "Local-only source verified at $head. No remote synchronization."
[pscustomobject]@{ RepositoryRoot=$root;Commit=$head;Upstream="local-only/$tree" }
