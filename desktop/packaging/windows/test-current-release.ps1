#Requires -Version 7.0
# Exercise the same-version fast path using throwaway files and fake process
# records. Never start or stop an application, contact SCM or update a profile.
[CmdletBinding()]
param()
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$errorsFound = $null
$source = Join-Path $PSScriptRoot 'switch-windows-runtime.ps1'
$ast = [Management.Automation.Language.Parser]::ParseFile($source,[ref]$null,[ref]$errorsFound)
if ($errorsFound.Count) { throw $errorsFound[0] }
foreach ($functionName in 'Test-CurrentRelease','Assert-LocalEntry') {
    $defs = @($ast.FindAll({param($node)
        $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $functionName
    },$true))
    if ($defs.Count -ne 1) {throw "Missing function $functionName"}
    Set-Item -Path "Function:\$functionName" -Value $defs[0].Body.GetScriptBlock()
}
function Get-OwnedProcess([string]$Base) {
    foreach ($file in $instances) { [pscustomobject]@{Path=(Join-Path $Base $file)} }
}
function Test-RemapEnabled { $true }
function Read-NativeUnits { [pscustomobject]@{running=$true;lastError=$unitError} }
$workspace = [IO.Directory]::CreateTempSubdirectory('mpt-install-probe-').FullName
$live = $workspace
$data = Join-Path $workspace 'data'
$instances = @('mpt-core.exe','MyPowerTools.exe','mpt-remap.exe')
$unitError = ''
$created = [Collections.Generic.List[string]]::new()
$folders = [Collections.Generic.HashSet[string]]::new()
$expected = @{files=@{};sourceCommit='b' * 40}
$receipt = @{files=@{};sourceCommit=$expected.sourceCommit;configuration='Release';appSubdir='.';dataRoot=$data;runtime='rust-native'}
function New-ProbeFile([string]$Name,[string]$Text) {
    $file = [IO.Path]::GetFullPath((Join-Path $workspace $Name))
    if (!$file.StartsWith($workspace+'\',[StringComparison]::OrdinalIgnoreCase)) { throw 'Fixture escaped test area' }
    $dir = [IO.Path]::GetDirectoryName($file)
    [void][IO.Directory]::CreateDirectory($dir)
    while ($dir -ne $workspace) {
        [void]$folders.Add($dir)
        $dir = [IO.Path]::GetDirectoryName($dir)
    }
    [IO.File]::WriteAllText($file,$Text)
    $created.Add($file)
    return (Get-FileHash -LiteralPath $file).Hash
}
try {
    $spec = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'layout-spec.json') | ConvertFrom-Json
    foreach ($name in $spec.rootExecutables) {
        $expected.files[$name] = New-ProbeFile $name $name
        $receipt.files[$name] = $expected.files[$name]
    }
    foreach ($alias in 'Cli\MyPowerTools.Cli.exe','TransferMcpCLI\MyPowerTools.Cli.exe') {
        $receipt.files[$alias] = New-ProbeFile $alias 'mpt.exe'
    }
    $alias = 'TransferMcp\Server\MyPowerTools.TransferMcp.exe'
    $receipt.files[$alias] = New-ProbeFile $alias 'mpt-transfer-mcp.exe'
    $null = New-ProbeFile 'dev-update.manifest.json' ($receipt | ConvertTo-Json -Depth 5)
    if (!(Test-CurrentRelease $expected)) {throw 'Healthy same-version fast path rejected'}
    'test same_version_skips_restart ... ok'
    $instances = @('mpt-core.exe','MyPowerTools.exe')
    if (Test-CurrentRelease $expected) {throw 'Missing companion accepted'}
    $instances += 'mpt-remap.exe'
    $unitError = 'fixture failure'
    if (Test-CurrentRelease $expected) {throw 'Unhealthy service accepted'}
    $unitError = ''
    $null = New-ProbeFile 'TransferMcp\http.token' 'test only'
    $null = New-ProbeFile 'data\ServiceManager\units\mpt-transfer-mcp.service.json' '{"autostart":true}'
    if (Test-CurrentRelease $expected) {throw 'Expected transfer companion'}
    $instances += 'mpt-transfer-mcp.exe'
    if (!(Test-CurrentRelease $expected)) {throw 'Transfer companion not recognized'}
    'test same_version_verifies_running_services ... ok'
    [IO.File]::WriteAllText((Join-Path $live $alias),'damaged')
    if (Test-CurrentRelease $expected) {throw 'Changed compatibility binary accepted'}
    'test same_version_rechecks_all_file_hashes ... ok'
    'test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out'
} finally {
    foreach ($file in $created) { [IO.File]::Delete($file) }
    foreach ($dir in $folders | Sort-Object Length -Descending) { [IO.Directory]::Delete($dir,$false) }
    [IO.Directory]::Delete($workspace,$false)
}
