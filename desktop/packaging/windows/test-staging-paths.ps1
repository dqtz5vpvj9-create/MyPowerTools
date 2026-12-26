#Requires -Version 7.0
<#
.SYNOPSIS
  Self-contained rejection and safety tests for stage-windows-release.ps1 path guards.

.DESCRIPTION
  Runs strictly inside a unique temporary directory under [IO.Path]::GetTempPath().
  Does not perform any packaging installs, downloads, signing, or external side effects.
  Emits "test staging_rejects_alias_and_unowned ... ok" when all assertions pass.
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$stageScript = Join-Path $PSScriptRoot 'stage-windows-release.ps1'
$specPath = Join-Path $PSScriptRoot 'layout-spec.json'
if (-not [IO.File]::Exists($stageScript)) {
    throw "Missing staging script: $stageScript"
}
if (-not [IO.File]::Exists($specPath)) {
    throw "Missing layout spec: $specPath"
}

$spec = Get-Content -LiteralPath $specPath -Raw -Encoding UTF8 | ConvertFrom-Json
$requiredExecutables = @($spec.rootExecutables | ForEach-Object { [string]$_ })

$tempBase = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$testRootName = "mpt-staging-paths-test-" + [Guid]::NewGuid().ToString('N')
$testRoot = Join-Path $tempBase $testRootName
$createdReparsePoints = [Collections.Generic.List[string]]::new()

function Write-TextUtf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )

    $parent = Split-Path -Parent $Path
    if (-not [string]::IsNullOrEmpty($parent) -and -not [IO.Directory]::Exists($parent)) {
        New-Item -ItemType Directory -Path $parent -ErrorAction Stop | Out-Null
    }
    [IO.File]::WriteAllText($Path, $Content, [Text.UTF8Encoding]::new($false))
}

function New-MockRustBinaryDir {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (-not [IO.Directory]::Exists($Path)) {
        New-Item -ItemType Directory -Path $Path -ErrorAction Stop | Out-Null
    }
    foreach ($exe in $requiredExecutables) {
        Write-TextUtf8NoBom -Path (Join-Path $Path $exe) -Content "mock-native-$exe"
    }
}

function New-TestDirLink {
    param(
        [Parameter(Mandatory = $true)][string]$LinkPath,
        [Parameter(Mandatory = $true)][string]$TargetPath
    )

    if ($IsWindows) {
        New-Item -ItemType Junction -Path $LinkPath -Target $TargetPath -ErrorAction Stop | Out-Null
    }
    else {
        New-Item -ItemType SymbolicLink -Path $LinkPath -Target $TargetPath -ErrorAction Stop | Out-Null
    }
    $createdReparsePoints.Add($LinkPath)
}

function Remove-TestRootNoReparse {
    param([Parameter(Mandatory = $true)][string]$RootPath)

    $rootFull = [IO.Path]::GetFullPath($RootPath).TrimEnd('\', '/')
    $baseFull = $tempBase.TrimEnd('\', '/')
    $leaf = Split-Path -Leaf $rootFull
    if (-not $rootFull.StartsWith($baseFull + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase) -or
        $leaf -notmatch '^mpt-staging-paths-test-[0-9a-f]{32}$') {
        throw "Refusing to clean unexpected test root: $rootFull"
    }
    if (-not [IO.Directory]::Exists($rootFull)) {
        return
    }

    $rootPrefix = $rootFull + [IO.Path]::DirectorySeparatorChar
    $filesToDelete = [Collections.Generic.List[string]]::new()
    $dirsPostOrder = [Collections.Generic.List[string]]::new()
    $stack = [Collections.Generic.Stack[string]]::new()
    $stack.Push($rootFull)

    while ($stack.Count -gt 0) {
        $dirPath = $stack.Pop()
        $dirsPostOrder.Add($dirPath)
        $dirInfo = [IO.DirectoryInfo]::new($dirPath)
        foreach ($entry in $dirInfo.EnumerateFileSystemInfos()) {
            if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Unexpected reparse point left during test cleanup: $($entry.FullName)"
            }
            if (-not $entry.FullName.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing to clean entry outside test root: $($entry.FullName)"
            }
            if (($entry.Attributes -band [IO.FileAttributes]::Directory) -ne 0) {
                $stack.Push($entry.FullName)
            }
            else {
                $filesToDelete.Add($entry.FullName)
            }
        }
    }

    foreach ($filePath in $filesToDelete) {
        [IO.File]::Delete($filePath)
    }
    for ($i = $dirsPostOrder.Count - 1; $i -ge 0; $i--) {
        [IO.Directory]::Delete($dirsPostOrder[$i], $false)
    }
}

function Assert-StageRejected {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][hashtable]$Arguments,
        [Parameter(Mandatory = $true)][string]$ExpectedPattern
    )

    $threw = $false
    $message = ''
    try {
        $output = & $stageScript @Arguments
        throw "FAIL [$Name]: expected rejection, but stage-windows-release.ps1 succeeded: $output"
    }
    catch {
        if ($_.Exception.Message.StartsWith("FAIL [$Name]:", [StringComparison]::Ordinal)) {
            throw
        }
        $threw = $true
        $message = $_.Exception.Message
    }

    if (-not $threw) {
        throw "FAIL [$Name]: command did not fail as expected."
    }
    if ($message -notmatch $ExpectedPattern) {
        throw "FAIL [$Name]: error did not match /$ExpectedPattern/. Actual: $message"
    }
}

function Assert-True {
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )

    if (-not $Condition) {
        throw "FAIL: $Message"
    }
}

New-Item -ItemType Directory -Path $testRoot -ErrorAction Stop | Out-Null
try {
    # Static guard: staging script must never call recursive deletion APIs.
    $nonCommentLines = Get-Content -LiteralPath $stageScript | Where-Object { $_ -notmatch '^\s*#' }
    $recursiveRemovals = @($nonCommentLines | Where-Object { $_ -match '\bRemove-Item\b.*-Recurse\b' })
    Assert-True ($recursiveRemovals.Count -eq 0) "stage-windows-release.ps1 must not call Remove-Item -Recurse: $($recursiveRemovals -join '; ')"
    $recursiveDirDeletes = @($nonCommentLines | Where-Object { $_ -match 'Directory\]::Delete\([^,]+,\s*\$true' })
    Assert-True ($recursiveDirDeletes.Count -eq 0) "stage-windows-release.ps1 must not call Directory::Delete recursively."

    $binDir = Join-Path $testRoot 'bin'
    $assetsDir = Join-Path $testRoot 'assets'
    $pubKeyFile = Join-Path $testRoot 'ota-pub.txt'
    $unrelatedDir = Join-Path $testRoot 'unrelated'
    $unrelatedSub = Join-Path $unrelatedDir 'existing-sub'
    New-MockRustBinaryDir -Path $binDir
    Write-TextUtf8NoBom -Path (Join-Path $assetsDir 'icon.txt') -Content 'icon-data'
    Write-TextUtf8NoBom -Path $pubKeyFile -Content (('a' * 64) + "`n")
    Write-TextUtf8NoBom -Path (Join-Path $unrelatedDir 'keep-unrelated.txt') -Content 'untouched'
    New-Item -ItemType Directory -Path $unrelatedSub -ErrorAction Stop | Out-Null

    # 1. Positive: fresh unique sibling child under test root succeeds with zip/manifest/feed.
    $freshOut = Join-Path $testRoot 'out-fresh'
    $resJson = & $stageScript -BinaryDir $binDir -OutputDir $freshOut -Version '1.0.0' -Channel 'local' -AssetsDir $assetsDir -PublicKeyFile $pubKeyFile -CreateZip -AllowUnsigned
    $res = $resJson | ConvertFrom-Json
    Assert-True ($res.success -eq $true) "Fresh unique output dir staging should succeed."
    Assert-True ([IO.File]::Exists((Join-Path $freshOut 'MyPowerTools.exe'))) "MyPowerTools.exe missing in fresh output."
    Assert-True ([IO.File]::Exists((Join-Path $freshOut 'assets\icon.txt'))) "Asset missing in fresh output."
    Assert-True ([IO.File]::Exists((Join-Path $freshOut 'ota-signing-public-key.txt'))) "Public key missing in fresh output."
    Assert-True ([IO.File]::Exists((Join-Path $freshOut 'build-provenance.json'))) "build-provenance.json missing."
    Assert-True ([IO.File]::Exists((Join-Path $freshOut 'MyPowerTools-win-x64.manifest.json'))) "Manifest missing in fresh output."
    Assert-True ([IO.File]::Exists((Join-Path $testRoot 'MyPowerTools-win-x64.zip'))) "Zip missing in output parent."
    Assert-True ([IO.File]::Exists((Join-Path $testRoot 'MyPowerTools-win-x64.zip.sha256'))) "Zip sha256 missing in output parent."
    Assert-True ([IO.File]::Exists((Join-Path $testRoot 'MyPowerTools-win-x64.manifest.json'))) "External manifest missing in output parent."
    Assert-True ([IO.File]::Exists((Join-Path $testRoot 'channel-local.json'))) "Unsigned feed missing in output parent."
    $leftoverTemp = @(Get-ChildItem -LiteralPath $testRoot -Force | Where-Object { $_.Name -like '.mpt-stage-*' })
    Assert-True ($leftoverTemp.Count -eq 0) "No .mpt-stage-* temp/backup dirs should remain after success."

    # 2. Positive: fresh unique child under nested output parent (workspace-sibling layout) succeeds.
    $nestedParent = Join-Path $testRoot 'ws-out'
    $nestedOut = Join-Path $nestedParent 'fresh-child'
    $nestedRes = (& $stageScript -BinaryDir $binDir -OutputDir $nestedOut -Version '1.0.1' -Channel 'local' -CreateZip) | ConvertFrom-Json
    Assert-True ($nestedRes.success -eq $true) "Nested fresh unique child staging should succeed."
    Assert-True ([IO.File]::Exists((Join-Path $nestedOut 'MyPowerTools.exe'))) "MyPowerTools.exe missing in nested output."
    Assert-True ([IO.File]::Exists((Join-Path $nestedParent 'MyPowerTools-win-x64.zip'))) "Zip missing in nested output parent."

    # 3. Positive: existing empty real directory succeeds without recursive deletion.
    $emptyOut = Join-Path $testRoot 'out-empty'
    New-Item -ItemType Directory -Path $emptyOut -ErrorAction Stop | Out-Null
    $emptyRes = (& $stageScript -BinaryDir $binDir -OutputDir $emptyOut -Version '1.0.2' -Channel 'local') | ConvertFrom-Json
    Assert-True ($emptyRes.success -eq $true) "Empty real output dir staging should succeed."
    Assert-True ([IO.File]::Exists((Join-Path $emptyOut 'MyPowerTools.exe'))) "MyPowerTools.exe missing in empty output."

    # 4. Reject: existing non-empty / unowned OutputDir refused and sentinel preserved.
    $unownedOut = Join-Path $testRoot 'out-unowned'
    $sentinelFile = Join-Path $unownedOut 'keep.txt'
    $nestedSentinel = Join-Path $unownedOut 'sub\data.txt'
    Write-TextUtf8NoBom -Path $sentinelFile -Content 'sentinel-do-not-delete'
    Write-TextUtf8NoBom -Path $nestedSentinel -Content 'nested-sentinel'
    Assert-StageRejected -Name 'unowned-nonempty-output' -Arguments @{
        BinaryDir = $binDir
        OutputDir = $unownedOut
        Version = '1.0.0'
        Channel = 'local'
    } -ExpectedPattern 'non-empty or unowned'
    Assert-True ([IO.File]::Exists($sentinelFile) -and [IO.File]::ReadAllText($sentinelFile) -eq 'sentinel-do-not-delete') "Unowned sentinel file was modified or removed."
    Assert-True ([IO.File]::Exists($nestedSentinel) -and [IO.File]::ReadAllText($nestedSentinel) -eq 'nested-sentinel') "Unowned nested sentinel file was modified or removed."
    $backupLeftovers = @(Get-ChildItem -LiteralPath $testRoot -Force | Where-Object { $_.Name -like '.mpt-stage-old-*' })
    Assert-True ($backupLeftovers.Count -eq 0) "No backup directory should be created."

    # 5. Reject: existing non-directory file as OutputDir refused.
    $fileOut = Join-Path $testRoot 'out-file'
    Write-TextUtf8NoBom -Path $fileOut -Content 'keep-file'
    Assert-StageRejected -Name 'file-as-output' -Arguments @{
        BinaryDir = $binDir
        OutputDir = $fileOut
        Version = '1.0.0'
        Channel = 'local'
    } -ExpectedPattern 'non-directory'
    Assert-True ([IO.File]::ReadAllText($fileOut) -eq 'keep-file') "Existing file at OutputDir was altered."

    # 6. Reject: overlapping OutputDir and BinaryDir (equal, inside, containing, dot-dot, case, prefix).
    Assert-StageRejected -Name 'output-equals-binary' -Arguments @{
        BinaryDir = $binDir; OutputDir = $binDir; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    $insideBin = Join-Path $binDir 'nested-out'
    Assert-StageRejected -Name 'output-inside-binary' -Arguments @{
        BinaryDir = $binDir; OutputDir = $insideBin; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'
    Assert-True (-not [IO.Directory]::Exists($insideBin)) "OutputDir inside BinaryDir must not be created."

    $binParent = Join-Path $testRoot 'bin-parent'
    $binNested = Join-Path $binParent 'bin'
    New-MockRustBinaryDir -Path $binNested
    Assert-StageRejected -Name 'output-contains-binary' -Arguments @{
        BinaryDir = $binNested; OutputDir = $binParent; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'
    Assert-True ([IO.File]::Exists((Join-Path $binNested 'MyPowerTools.exe'))) "BinaryDir contents must remain untouched."

    Assert-StageRejected -Name 'output-dotdot-alias-binary' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $nestedParent '..\bin'); Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    if ($IsWindows) {
        Assert-StageRejected -Name 'output-case-alias-binary' -Arguments @{
            BinaryDir = $binDir; OutputDir = $binDir.ToUpperInvariant(); Version = '1.0.0'; Channel = 'local'
        } -ExpectedPattern 'overlap'

        Assert-StageRejected -Name 'output-extended-prefix-alias-binary' -Arguments @{
            BinaryDir = $binDir; OutputDir = ('\\?\' + $binDir); Version = '1.0.0'; Channel = 'local'
        } -ExpectedPattern 'overlap'

        Assert-StageRejected -Name 'output-trailing-dot-alias' -Arguments @{
            BinaryDir = $binDir; OutputDir = ($binDir + '.'); Version = '1.0.0'; Channel = 'local'
        } -ExpectedPattern 'trailing dot or space'
    }

    Assert-StageRejected -Name 'output-is-root' -Arguments @{
        BinaryDir = $binDir; OutputDir = [IO.Path]::GetPathRoot($testRoot); Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'filesystem root'

    # 7. Reject: overlapping AssetsDir and PublicKeyFile.
    Assert-StageRejected -Name 'output-equals-assets' -Arguments @{
        BinaryDir = $binDir; OutputDir = $assetsDir; AssetsDir = $assetsDir; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    Assert-StageRejected -Name 'output-inside-assets' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $assetsDir 'sub'); AssetsDir = $assetsDir; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    $assetsParent = Join-Path $testRoot 'assets-parent'
    $assetsNested = Join-Path $assetsParent 'assets'
    Write-TextUtf8NoBom -Path (Join-Path $assetsNested 'a.txt') -Content 'asset'
    Assert-StageRejected -Name 'output-contains-assets' -Arguments @{
        BinaryDir = $binDir; OutputDir = $assetsParent; AssetsDir = $assetsNested; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    Assert-StageRejected -Name 'output-equals-public-key' -Arguments @{
        BinaryDir = $binDir; OutputDir = $pubKeyFile; PublicKeyFile = $pubKeyFile; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    $pubParent = Join-Path $testRoot 'pub-parent'
    $pubNested = Join-Path $pubParent 'ota-pub.txt'
    Write-TextUtf8NoBom -Path $pubNested -Content (('b' * 64) + "`n")
    Assert-StageRejected -Name 'output-contains-public-key' -Arguments @{
        BinaryDir = $binDir; OutputDir = $pubParent; PublicKeyFile = $pubNested; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'

    # 8. Reject: OutputDir overlapping packaging script directory.
    $scriptChild = Join-Path $PSScriptRoot 'tmp-should-never-exist'
    Assert-StageRejected -Name 'output-inside-script-dir' -Arguments @{
        BinaryDir = $binDir; OutputDir = $scriptChild; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'overlap'
    Assert-True (-not [IO.Directory]::Exists($scriptChild)) "Must not create directory inside packaging script dir."

    # 9. Reject: OutputDir colliding with archive/sidecar names when -CreateZip is enabled.
    $collideRoot = Join-Path $testRoot 'zip-collide'
    Assert-StageRejected -Name 'output-equals-zip-name' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $collideRoot 'MyPowerTools-win-x64.zip'); Version = '1.0.0'; Channel = 'local'; CreateZip = $true
    } -ExpectedPattern '(overlap|archive/sidecar)'
    Assert-StageRejected -Name 'output-equals-zip-sha-name' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $collideRoot 'MyPowerTools-win-x64.zip.sha256'); Version = '1.0.0'; Channel = 'local'; CreateZip = $true
    } -ExpectedPattern '(overlap|archive/sidecar)'
    Assert-StageRejected -Name 'output-equals-external-manifest-name' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $collideRoot 'MyPowerTools-win-x64.manifest.json'); Version = '1.0.0'; Channel = 'local'; CreateZip = $true
    } -ExpectedPattern '(overlap|archive/sidecar)'
    Assert-StageRejected -Name 'output-equals-feed-name' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $collideRoot 'channel-local.json'); Version = '1.0.0'; Channel = 'local'; CreateZip = $true; AllowUnsigned = $true
    } -ExpectedPattern '(overlap|archive/sidecar)'

    # 10. Reject: unintended overwrite of existing sibling archive / sidecar files.
    foreach ($case in @(
        @{ Name = 'existing-zip'; File = 'MyPowerTools-win-x64.zip'; AllowUnsigned = $false; Body = 'keep-zip' },
        @{ Name = 'existing-zip-sha'; File = 'MyPowerTools-win-x64.zip.sha256'; AllowUnsigned = $false; Body = 'keep-sha' },
        @{ Name = 'existing-external-manifest'; File = 'MyPowerTools-win-x64.manifest.json'; AllowUnsigned = $false; Body = 'keep-manifest' },
        @{ Name = 'existing-feed'; File = 'channel-local.json'; AllowUnsigned = $true; Body = 'keep-feed' }
    )) {
        $caseParent = Join-Path $testRoot ("overwrite-" + $case.Name)
        $existingArtifact = Join-Path $caseParent $case.File
        Write-TextUtf8NoBom -Path $existingArtifact -Content $case.Body
        $caseOut = Join-Path $caseParent 'fresh-out'
        $callArgs = @{
            BinaryDir = $binDir
            OutputDir = $caseOut
            Version = '1.0.0'
            Channel = 'local'
            CreateZip = $true
        }
        if ($case.AllowUnsigned) {
            $callArgs.AllowUnsigned = $true
        }
        Assert-StageRejected -Name $case.Name -Arguments $callArgs -ExpectedPattern 'overwrite existing release artifact'
        Assert-True ([IO.File]::ReadAllText($existingArtifact) -eq $case.Body) "Existing artifact '$($case.File)' must not be overwritten."
        Assert-True (-not [IO.Directory]::Exists($caseOut)) "OutputDir must not be created when artifact collision occurs ($($case.Name))."
    }

    # 11. Reject: reparse points / directory junction aliases and traversal.
    $juncBin = Join-Path $testRoot 'junc-bin'
    New-TestDirLink -LinkPath $juncBin -TargetPath $binDir

    Assert-StageRejected -Name 'output-is-junction-to-binary' -Arguments @{
        BinaryDir = $binDir; OutputDir = $juncBin; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern '(overlap|reparse point)'

    Assert-StageRejected -Name 'output-inside-junction-to-binary' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $juncBin 'sub-out'); Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern '(overlap|reparse point)'
    Assert-True (-not [IO.Directory]::Exists((Join-Path $binDir 'sub-out'))) "Must not create directory inside BinaryDir via junction."

    $outFromJuncBin = Join-Path $testRoot 'out-from-junc-bin'
    Assert-StageRejected -Name 'binary-is-junction' -Arguments @{
        BinaryDir = $juncBin; OutputDir = $outFromJuncBin; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'
    Assert-True (-not [IO.Directory]::Exists($outFromJuncBin)) "OutputDir must not be created when BinaryDir is a reparse point."

    $juncUnrelated = Join-Path $testRoot 'junc-unrelated'
    New-TestDirLink -LinkPath $juncUnrelated -TargetPath $unrelatedDir

    Assert-StageRejected -Name 'output-is-junction-unrelated' -Arguments @{
        BinaryDir = $binDir; OutputDir = $juncUnrelated; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'
    Assert-True ([IO.File]::ReadAllText((Join-Path $unrelatedDir 'keep-unrelated.txt')) -eq 'untouched') "Unrelated target behind junction must remain untouched."

    Assert-StageRejected -Name 'output-under-junction-unrelated' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $juncUnrelated 'fresh-under-junc'); Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'
    Assert-True (-not [IO.Directory]::Exists((Join-Path $unrelatedDir 'fresh-under-junc'))) "Must not traverse junction parent to create OutputDir."

    if ($IsWindows) {
        Assert-StageRejected -Name 'output-under-nested-existing-dir-via-junction' -Arguments @{
            BinaryDir = $binDir; OutputDir = (Join-Path $juncUnrelated 'existing-sub\fresh-nested'); Version = '1.0.0'; Channel = 'local'
        } -ExpectedPattern 'reparse point'
        Assert-True (-not [IO.Directory]::Exists((Join-Path $unrelatedSub 'fresh-nested'))) "Must not traverse ancestor junction through existing subdirectory."
    }

    $binWithJunc = Join-Path $testRoot 'bin-with-junc'
    New-MockRustBinaryDir -Path $binWithJunc
    New-TestDirLink -LinkPath (Join-Path $binWithJunc 'escape-link') -TargetPath $unrelatedDir
    $outJuncInBin = Join-Path $testRoot 'out-junc-in-bin'
    Assert-StageRejected -Name 'junction-inside-binary-dir' -Arguments @{
        BinaryDir = $binWithJunc; OutputDir = $outJuncInBin; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'
    Assert-True (-not [IO.Directory]::Exists($outJuncInBin)) "OutputDir must not be created when BinaryDir contains a reparse point."

    $juncAssets = Join-Path $testRoot 'junc-assets'
    New-TestDirLink -LinkPath $juncAssets -TargetPath $assetsDir
    Assert-StageRejected -Name 'assets-is-junction' -Arguments @{
        BinaryDir = $binDir; OutputDir = (Join-Path $testRoot 'out-junc-assets'); AssetsDir = $juncAssets; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'

    $assetsWithJunc = Join-Path $testRoot 'assets-with-junc'
    Write-TextUtf8NoBom -Path (Join-Path $assetsWithJunc 'icon.txt') -Content 'ok'
    New-TestDirLink -LinkPath (Join-Path $assetsWithJunc 'escape-assets') -TargetPath $unrelatedDir
    $outJuncInAssets = Join-Path $testRoot 'out-junc-in-assets'
    Assert-StageRejected -Name 'junction-inside-assets-dir' -Arguments @{
        BinaryDir = $binDir; OutputDir = $outJuncInAssets; AssetsDir = $assetsWithJunc; Version = '1.0.0'; Channel = 'local'
    } -ExpectedPattern 'reparse point'
    Assert-True (-not [IO.Directory]::Exists($outJuncInAssets)) "OutputDir must not be created when AssetsDir contains a reparse point."

    Write-Output 'test staging_rejects_alias_and_unowned ... ok'
}
finally {
    for ($i = $createdReparsePoints.Count - 1; $i -ge 0; $i--) {
        $linkPath = $createdReparsePoints[$i]
        try {
            $attrs = [IO.File]::GetAttributes($linkPath)
            if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                if (($attrs -band [IO.FileAttributes]::Directory) -ne 0) {
                    [IO.Directory]::Delete($linkPath, $false)
                }
                else {
                    [IO.File]::Delete($linkPath)
                }
            }
        }
        catch {
            Write-Warning "Failed to unlink test reparse point '$linkPath': $($_.Exception.Message)"
        }
    }
    Remove-TestRootNoReparse -RootPath $testRoot
}
