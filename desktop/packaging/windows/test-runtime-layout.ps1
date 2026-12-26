#Requires -Version 7.0
<#
.SYNOPSIS
  Read-only validator for a clean prepared offline MyPowerTools runtime payload.

.DESCRIPTION
  Verifies that -Root contains only the clean offline runtime layout produced by
  scripts/stage-tool-runtimes.ps1:
    Runtimes/Python312
    Runtimes/Doubao/{.venv,mcp_server,planner,tool_server}
    Runtimes/SmartBird
    Tools/AndroidPlatformTools

  Enforces:
    - No reparse points on -Root, any ancestor of -Root (including behind '..'),
      or any entry within the payload tree.
    - Exact required directories and required files matching
      scripts/stage-tool-runtimes.ps1 (plus runtime entrypoint requirements from
      switch-windows-runtime.ps1).
    - Exclusion of token/secret/credential/private-key files and .NET artifacts
      (directory/file patterns and PE CLR COM descriptor inspection) without
      rejecting legitimate Python modules such as secrets.py, public CA bundles
      (certifi cacert.pem inside site-packages), or example/template files.
    - Exclusion of VCS metadata and clean-stage Doubao caches/logs/temp files.
    - Bounded, sanitized diagnostics with zero file-content or secret output.
    - Zero filesystem mutations, zero process launches, and zero network access
      during validation.

  Pass -SelfTest to run deterministic synthetic-fixture regressions (including
  Assert-OfflineRuntime) inside an isolated temporary directory with bounded
  no-follow cleanup.
#>
[CmdletBinding(DefaultParameterSetName = 'Validate')]
param(
    [Parameter(Mandatory = $true, ParameterSetName = 'Validate', Position = 0)]
    [string]$Root,

    [Parameter(Mandatory = $true, ParameterSetName = 'SelfTest')]
    [switch]$SelfTest
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$script:MaxDiagnosticIssues = 25
$script:MaxDiagnosticTextChars = 240
$script:MaxSummaryChars = 4096
$script:MaxTraversalEntries = 100000
$script:MaxTraversalDepth = 32
$script:MaxCleanupEntries = 50000

$script:WindowsReservedNames = @(
    'CON', 'PRN', 'AUX', 'NUL',
    'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9',
    'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9'
)

$script:ContainerAllowlists = @{
    ''                = @('Runtimes', 'Tools')
    'Runtimes'        = @('Python312', 'Doubao', 'SmartBird')
    'Runtimes/Doubao' = @('.venv', 'mcp_server', 'planner', 'tool_server')
    'Tools'           = @('AndroidPlatformTools')
}

$script:RequiredDirectories = @(
    'Runtimes',
    'Tools',
    'Runtimes/Python312',
    'Runtimes/Python312/Lib/site-packages',
    'Runtimes/Doubao',
    'Runtimes/Doubao/.venv',
    'Runtimes/Doubao/mcp_server',
    'Runtimes/Doubao/planner',
    'Runtimes/Doubao/tool_server',
    'Runtimes/SmartBird',
    'Tools/AndroidPlatformTools'
)

$script:RequiredFiles = @(
    @{ Path = 'Runtimes/Python312/python.exe';                               Owner = 'Runtimes/Python312';          AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/.venv/pyvenv.cfg';                            Owner = 'Runtimes/Doubao/.venv';       AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/.venv/Scripts/python.exe';                    Owner = 'Runtimes/Doubao/.venv';       AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/.venv/Scripts/mcp-server.exe';                Owner = 'Runtimes/Doubao/.venv';       AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/tool_server/main.py';                         Owner = 'Runtimes/Doubao/tool_server'; AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/tool_server/config.toml';                     Owner = 'Runtimes/Doubao/tool_server'; AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/mcp_server/src/mcp_server/main.py';           Owner = 'Runtimes/Doubao/mcp_server';  AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/planner/src/planner/app.py';                  Owner = 'Runtimes/Doubao/planner';     AllowEmpty = $false }
    @{ Path = 'Runtimes/Doubao/planner/config.toml';                         Owner = 'Runtimes/Doubao/planner';     AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/smartbird_thermostat.py';       Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/smartbird_thermostat_service.py'; Owner = 'Runtimes/SmartBird';        AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/smartbird_thermostat_task.py';  Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/energy_server.py';              Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/energy_server_task.py';         Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/energy_control_impl.py';        Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/test_tools/usbmeter_hid_backend.py';       Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/py_modules/logging_lib.py';                Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/py_modules/__init__.py';                   Owner = 'Runtimes/SmartBird';          AllowEmpty = $true  }
    @{ Path = 'Runtimes/SmartBird/requirements-energy-runtime.txt';          Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/scripts/install-smartbird-thermostat-task.ps1'; Owner = 'Runtimes/SmartBird';     AllowEmpty = $false }
    @{ Path = 'Runtimes/SmartBird/scripts/install-energy-server-task.ps1';   Owner = 'Runtimes/SmartBird';          AllowEmpty = $false }
    @{ Path = 'Tools/AndroidPlatformTools/adb.exe';                          Owner = 'Tools/AndroidPlatformTools';  AllowEmpty = $false }
    @{ Path = 'Tools/AndroidPlatformTools/AdbWinApi.dll';                    Owner = 'Tools/AndroidPlatformTools';  AllowEmpty = $false }
    @{ Path = 'Tools/AndroidPlatformTools/AdbWinUsbApi.dll';                 Owner = 'Tools/AndroidPlatformTools';  AllowEmpty = $false }
    @{ Path = 'Tools/AndroidPlatformTools/libwinpthread-1.dll';              Owner = 'Tools/AndroidPlatformTools';  AllowEmpty = $false }
)

$script:VcsDirectories = @('.git', '.hg', '.svn')
$script:DoubaoServiceExcludedDirs = @(
    '.git', '.hg', '.svn', '.cache', '.mypy_cache', '.pytest_cache',
    '.ruff_cache', '.venv', '__pycache__', 'log', 'logs'
)
$script:DoubaoVenvExcludedDirs = @('__pycache__', '.cache')
$script:DoubaoExcludedExtensions = @('.log', '.pyc', '.pyo', '.tmp')

$script:ForbiddenDotNetExactFiles = @(
    'hostfxr.dll',
    'hostpolicy.dll',
    'coreclr.dll',
    'clrjit.dll',
    'mscoree.dll',
    'mscorlib.dll',
    'system.private.corelib.dll',
    'mypowertools.dll',
    'mypowertools.exe'
)
$script:ForbiddenDotNetExactDirs = @(
    'microsoft.netcore.app',
    'microsoft.aspnetcore.app',
    'microsoft.windowsdesktop.app'
)

$script:SensitiveExactFiles = @(
    '.env', '.netrc', '_netrc', '.npmrc', '.pypirc', '.git-credentials', '.htpasswd',
    'id_rsa', 'id_ed25519', 'id_ecdsa', 'id_dsa', 'authorized_keys', 'known_hosts',
    'token', 'tokens', 'secret', 'secrets', 'credential', 'credentials',
    'apikey', 'api_key', 'api-key', 'passwd', 'password', 'passwords', 'privkey'
)
$script:SensitiveExtensions = @(
    '.token', '.tokens', '.secret', '.secrets', '.env',
    '.key', '.pem', '.pfx', '.p12', '.p8', '.jks', '.keystore',
    '.ppk', '.kdbx', '.dpapi', '.credential', '.credentials'
)
$script:AlwaysSensitiveDirs = @('.secrets', '.tokens', '.ssh', '.gnupg', '.aws', '.azure', '.kube')
$script:NonPackageSensitiveDirs = @('secrets', 'tokens')
$script:PythonCodeExtensions = @('.py', '.pyi', '.pyc', '.pyo', '.pyd', '.pxd', '.pyw')
$script:PeExtensions = @('.exe', '.dll', '.pyd')

function Format-SafeDiagnosticText {
    param(
        [AllowNull()][string]$Text,
        [int]$MaxChars = $script:MaxDiagnosticTextChars
    )

    if ([string]::IsNullOrEmpty($Text)) {
        return ''
    }
    $sanitized = [regex]::Replace($Text, '[\x00-\x1F\x7F]', '?')
    if ($sanitized.Length -gt $MaxChars) {
        if ($MaxChars -le 3) {
            return $sanitized.Substring(0, $MaxChars)
        }
        return $sanitized.Substring(0, $MaxChars - 3) + '...'
    }
    return $sanitized
}

function Add-LayoutIssue {
    param(
        [Parameter(Mandatory = $true)][hashtable]$State,
        [Parameter(Mandatory = $true)][string]$Message
    )

    $State.TotalIssues = [int]$State.TotalIssues + 1
    if ($State.Issues.Count -lt $script:MaxDiagnosticIssues) {
        $State.Issues.Add((Format-SafeDiagnosticText -Text $Message))
    }
    else {
        $State.Capped = $true
    }
}

function Format-BoundedIssueSummary {
    param(
        [Parameter(Mandatory = $true)][hashtable]$State,
        [Parameter(Mandatory = $true)][string]$RootLabel
    )

    $safeRoot = Format-SafeDiagnosticText -Text $RootLabel
    $countLabel = if ($State.Capped) {
        "more than $($script:MaxDiagnosticIssues) issue(s); diagnostics capped"
    }
    else {
        "$($State.TotalIssues) issue(s)"
    }
    $header = "Offline runtime layout validation failed for '$safeRoot' ($countLabel):"
    $lines = [Collections.Generic.List[string]]::new()
    $lines.Add($header)
    foreach ($issue in $State.Issues) {
        $lines.Add("  - $issue")
    }
    if ($State.Capped -or $State.TotalIssues -gt $State.Issues.Count) {
        $lines.Add("  - ... (additional issue(s) omitted; diagnostics capped at $($script:MaxDiagnosticIssues))")
    }
    $summary = $lines -join "`n"
    if ($summary.Length -gt $script:MaxSummaryChars) {
        return $summary.Substring(0, $script:MaxSummaryChars - 24) + "`n  - ... (truncated)"
    }
    return $summary
}

function Test-IsFilesystemRoot {
    param([Parameter(Mandatory = $true)][string]$Path)

    $rawRoot = [IO.Path]::GetPathRoot($Path)
    if ([string]::IsNullOrEmpty($rawRoot)) {
        return $false
    }
    $normPath = $Path.TrimEnd('\', '/')
    $normRoot = $rawRoot.TrimEnd('\', '/')
    return $normPath.Equals($normRoot, [StringComparison]::OrdinalIgnoreCase)
}

function Get-NormalizedNonRootTrimmed {
    param([Parameter(Mandatory = $true)][string]$Path)

    if (Test-IsFilesystemRoot -Path $Path) {
        return [IO.Path]::GetPathRoot($Path)
    }
    return $Path.TrimEnd('\', '/')
}

function Get-EntryAttributesOrNull {
    param([Parameter(Mandatory = $true)][string]$Path)

    try {
        return [IO.File]::GetAttributes($Path)
    }
    catch [IO.FileNotFoundException] { return $null }
    catch [IO.DirectoryNotFoundException] { return $null }
}

function Assert-NoReparseInPrefixWalk {
    param(
        [Parameter(Mandatory = $true)][string]$Candidate,
        [Parameter(Mandatory = $true)][string]$BaseDir
    )

    $sep = [IO.Path]::DirectorySeparatorChar
    $candSep = $Candidate.Replace('/', $sep).Replace('\', $sep)

    $prefix = ''
    $remainder = ''
    if ([IO.Path]::IsPathFullyQualified($candSep)) {
        $prefix = [IO.Path]::GetPathRoot($candSep)
        $remainder = $candSep.Substring($prefix.Length)
    }
    elseif ($IsWindows -and $candSep.StartsWith('\', [StringComparison]::Ordinal)) {
        $prefix = [IO.Path]::GetPathRoot($BaseDir)
        $remainder = $candSep.TrimStart('\')
    }
    else {
        $prefix = Get-NormalizedNonRootTrimmed -Path $BaseDir
        $remainder = $candSep
    }

    $cursor = $prefix
    while (-not [string]::IsNullOrEmpty($cursor)) {
        if (Test-IsFilesystemRoot -Path $cursor) {
            break
        }
        $baseAttrs = Get-EntryAttributesOrNull -Path $cursor
        if ($null -ne $baseAttrs -and ($baseAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing reparse point in runtime ancestor path: $(Format-SafeDiagnosticText -Text $cursor)"
        }
        $parent = [IO.Path]::GetDirectoryName($cursor)
        if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $cursor = $parent
    }

    foreach ($segment in $remainder.Split($sep, [StringSplitOptions]::RemoveEmptyEntries)) {
        if ($segment -eq '.') {
            continue
        }
        if ($segment -eq '..') {
            $trimmed = Get-NormalizedNonRootTrimmed -Path $prefix
            if (-not (Test-IsFilesystemRoot -Path $trimmed)) {
                $parent = [IO.Path]::GetDirectoryName($trimmed)
                if (-not [string]::IsNullOrEmpty($parent)) {
                    $prefix = $parent
                }
            }
            continue
        }
        $prefix = [IO.Path]::Combine($prefix, $segment)
        if (Test-IsFilesystemRoot -Path $prefix) {
            continue
        }
        $attrs = Get-EntryAttributesOrNull -Path $prefix
        if ($null -ne $attrs -and ($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing reparse point in runtime path or ancestor: $(Format-SafeDiagnosticText -Text $prefix)"
        }
    }
}

function Resolve-AndAssertSafeRoot {
    param(
        [Parameter(Mandatory = $true)]
        [AllowEmptyString()]
        [string]$Path
    )

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw 'Runtime root path must not be empty or whitespace.'
    }
    if ($Path.IndexOf([char]0) -ge 0) {
        throw 'Runtime root path must not contain NUL characters.'
    }
    foreach ($ch in $Path.ToCharArray()) {
        if ([int]$ch -lt 0x20) {
            throw 'Runtime root path must not contain control characters.'
        }
    }

    $candidate = $Path
    $slashNorm = $candidate.Replace('/', '\')

    if ($IsWindows) {
        if ($slashNorm.StartsWith('\\.\', [StringComparison]::Ordinal)) {
            throw "Refusing device namespace path: $(Format-SafeDiagnosticText -Text $Path)"
        }
        if ($slashNorm.StartsWith('\\?\UNC\', [StringComparison]::OrdinalIgnoreCase)) {
            throw "Refusing non-local UNC path: $(Format-SafeDiagnosticText -Text $Path)"
        }
        if ($slashNorm.StartsWith('\\?\', [StringComparison]::Ordinal)) {
            $rest = $slashNorm.Substring(4)
            if ($rest -notmatch '^[A-Za-z]:[\\/]') {
                throw "Refusing unsupported extended-length device path: $(Format-SafeDiagnosticText -Text $Path)"
            }
            $candidate = $rest
            $slashNorm = $candidate.Replace('/', '\')
        }
        if ($slashNorm.StartsWith('\\', [StringComparison]::Ordinal)) {
            throw "Refusing non-local UNC path: $(Format-SafeDiagnosticText -Text $Path)"
        }
        if ($candidate -match '^[A-Za-z]:(?![\\/])') {
            throw "Refusing drive-relative path: $(Format-SafeDiagnosticText -Text $Path)"
        }

        $colonCheck = $candidate
        if ($candidate.Length -ge 2 -and $candidate[0] -match '[A-Za-z]' -and $candidate[1] -eq ':') {
            $colonCheck = $candidate.Substring(2)
        }
        if ($colonCheck.Contains(':')) {
            throw "Refusing path containing unexpected colon (alternate data stream): $(Format-SafeDiagnosticText -Text $Path)"
        }

        foreach ($seg in ($candidate -split '[\\/]')) {
            if ([string]::IsNullOrEmpty($seg) -or $seg -eq '.' -or $seg -eq '..') {
                continue
            }
            if ($seg.Length -eq 2 -and $seg[0] -match '[A-Za-z]' -and $seg[1] -eq ':') {
                continue
            }
            if ($seg.EndsWith('.') -or $seg.EndsWith(' ')) {
                throw "Refusing path segment ending with dot or space: $(Format-SafeDiagnosticText -Text $Path)"
            }
            if ($seg.IndexOfAny([char[]]@('<', '>', '"', '|', '?', '*')) -ge 0) {
                throw "Refusing path containing invalid Windows filename characters: $(Format-SafeDiagnosticText -Text $Path)"
            }
            $stem = ($seg -split '\.', 2)[0]
            foreach ($reserved in $script:WindowsReservedNames) {
                if ($stem.Equals($reserved, [StringComparison]::OrdinalIgnoreCase)) {
                    throw "Refusing path containing reserved Windows device name '$reserved': $(Format-SafeDiagnosticText -Text $Path)"
                }
            }
        }
    }

    $baseDir = (Get-Location -PSProvider FileSystem).ProviderPath
    if ([IO.Path]::IsPathFullyQualified($candidate)) {
        $full = [IO.Path]::GetFullPath($candidate)
    }
    else {
        $full = [IO.Path]::GetFullPath($candidate, $baseDir)
    }

    if (Test-IsFilesystemRoot -Path $full) {
        throw "Refusing filesystem root as offline runtime root: $(Format-SafeDiagnosticText -Text $full)"
    }
    $full = Get-NormalizedNonRootTrimmed -Path $full

    if ($IsWindows) {
        $driveRoot = [IO.Path]::GetPathRoot($full)
        if (-not [string]::IsNullOrEmpty($driveRoot) -and $driveRoot -match '^[A-Za-z]:\\?$') {
            $driveInfo = [IO.DriveInfo]::new($driveRoot)
            if ($driveInfo.DriveType -eq [IO.DriveType]::Network -or
                $driveInfo.DriveType -eq [IO.DriveType]::NoRootDirectory -or
                $driveInfo.DriveType -eq [IO.DriveType]::Unknown) {
                throw "Refusing non-local drive ($($driveInfo.DriveType)) for offline runtime root: $(Format-SafeDiagnosticText -Text $full)"
            }
        }
    }

    # Check raw segments first so reparse points hidden behind '..' are still rejected.
    Assert-NoReparseInPrefixWalk -Candidate $candidate -BaseDir $baseDir

    # Check the canonical runtime root and every ancestor up to the filesystem root.
    $cursor = $full
    while (-not [string]::IsNullOrEmpty($cursor)) {
        if (Test-IsFilesystemRoot -Path $cursor) {
            break
        }
        $attrs = Get-EntryAttributesOrNull -Path $cursor
        if ($null -eq $attrs) {
            throw "Offline runtime root or ancestor does not exist: $(Format-SafeDiagnosticText -Text $cursor)"
        }
        if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing reparse point in runtime root or ancestor: $(Format-SafeDiagnosticText -Text $cursor)"
        }
        if (($attrs -band [IO.FileAttributes]::Directory) -eq 0) {
            throw "Offline runtime root or ancestor is not a directory: $(Format-SafeDiagnosticText -Text $cursor)"
        }
        $parent = [IO.Path]::GetDirectoryName($cursor)
        if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $cursor = $parent
    }

    return $full
}

function Test-IsExampleTemplateFileName {
    param([Parameter(Mandatory = $true)][string]$FileName)

    $lower = $FileName.ToLowerInvariant()
    if ($lower -match '\.(example|sample|template|tmpl)$') {
        return $true
    }
    $safeDocExt = 'json|toml|yaml|yml|env|ini|cfg|conf|txt|md|xml|properties|ps1|sh'
    if ($lower -match "\.(example|sample|template|tmpl)\.($safeDocExt)$") {
        return $true
    }
    if ($lower -match "[-_](example|sample|template)\.($safeDocExt)$") {
        return $true
    }
    return $false
}

function Get-SensitiveDirectoryViolation {
    param(
        [Parameter(Mandatory = $true)][string]$DirName,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )

    $lowerName = $DirName.ToLowerInvariant()
    $lowerRel = $RelativePath.ToLowerInvariant()
    if ($script:AlwaysSensitiveDirs -contains $lowerName) {
        return 'sensitive-directory'
    }
    if ($script:NonPackageSensitiveDirs -contains $lowerName) {
        if ($lowerRel -notmatch '^(runtimes/python312|runtimes/doubao/\.venv)/lib/site-packages/') {
            return 'sensitive-directory'
        }
    }
    return $null
}

function Get-SensitiveFileViolation {
    param(
        [Parameter(Mandatory = $true)][string]$FileName,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )

    if (Test-IsExampleTemplateFileName -FileName $FileName) {
        return $null
    }

    $lowerName = $FileName.ToLowerInvariant()
    $lowerRel = $RelativePath.ToLowerInvariant()
    $ext = [IO.Path]::GetExtension($lowerName)

    # Allow standard public CA certificate bundle shipped inside site-packages (e.g. certifi).
    if ($lowerName -eq 'cacert.pem' -and
        $lowerRel -match '^(runtimes/python312|runtimes/doubao/\.venv)/lib/site-packages/') {
        return $null
    }

    # Do not reject legitimate Python package modules such as secrets.py or token.py.
    if ($script:PythonCodeExtensions -contains $ext) {
        return $null
    }

    if ($script:SensitiveExactFiles -contains $lowerName) {
        return 'sensitive-filename'
    }
    if ($script:SensitiveExtensions -contains $ext) {
        return 'sensitive-extension'
    }
    if ($lowerName -match '^\.env(\..+)?$') {
        return 'env-file'
    }
    if ($lowerName -match '^private(\..+)?$') {
        return 'private-file'
    }
    if ($lowerName -match '(^|[-_.])(token|tokens|secret|secrets|credential|credentials|apikey|api[-_]?key|access[-_]?key|auth[-_]?key|client[-_]?secret|private[-_]?key|privkey|passphrase|passwd|password)($|[-_.])') {
        return 'sensitive-pattern'
    }
    return $null
}

function Get-DotNetDirectoryViolation {
    param(
        [Parameter(Mandatory = $true)][string]$DirName,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )

    $lowerName = $DirName.ToLowerInvariant()
    $lowerRel = $RelativePath.ToLowerInvariant()
    if ($script:ForbiddenDotNetExactDirs -contains $lowerName) {
        return 'dotnet-directory'
    }
    if ($lowerRel -match '(^|/)(runtime/dotnet|shared/microsoft\.(netcore|aspnetcore|windowsdesktop)\.app|host/fxr)$') {
        return 'dotnet-directory'
    }
    return $null
}

function Get-DotNetFileViolation {
    param([Parameter(Mandatory = $true)][string]$FileName)

    $lower = $FileName.ToLowerInvariant()
    if ($script:ForbiddenDotNetExactFiles -contains $lower) {
        return 'dotnet-file'
    }
    if ($lower.EndsWith('.runtimeconfig.json', [StringComparison]::Ordinal) -or
        $lower.EndsWith('.runtimeconfig.dev.json', [StringComparison]::Ordinal) -or
        $lower.EndsWith('.deps.json', [StringComparison]::Ordinal)) {
        return 'dotnet-metadata'
    }
    if (($lower.StartsWith('mypowertools.', [StringComparison]::Ordinal) -and
            ($lower.EndsWith('.dll', [StringComparison]::Ordinal) -or $lower.EndsWith('.exe', [StringComparison]::Ordinal))) -or
        $lower.StartsWith('microsoft.netcore.', [StringComparison]::Ordinal) -or
        $lower.StartsWith('microsoft.aspnetcore.', [StringComparison]::Ordinal) -or
        $lower.StartsWith('microsoft.windowsdesktop.', [StringComparison]::Ordinal)) {
        return 'dotnet-artifact'
    }
    return $null
}

function Get-StagingResidueDirectoryViolation {
    param(
        [Parameter(Mandatory = $true)][string]$DirName,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )

    $lowerName = $DirName.ToLowerInvariant()
    $lowerRel = $RelativePath.ToLowerInvariant()
    if ($script:VcsDirectories -contains $lowerName) {
        return 'vcs-directory'
    }
    if ($lowerRel -match '^runtimes/doubao/(tool_server|mcp_server|planner)/') {
        if ($script:DoubaoServiceExcludedDirs -contains $lowerName) {
            return 'doubao-excluded-directory'
        }
    }
    if ($lowerRel -match '^runtimes/doubao/\.venv/') {
        if ($script:DoubaoVenvExcludedDirs -contains $lowerName) {
            return 'doubao-venv-excluded-directory'
        }
    }
    return $null
}

function Get-StagingResidueFileViolation {
    param(
        [Parameter(Mandatory = $true)][string]$FileName,
        [Parameter(Mandatory = $true)][string]$RelativePath
    )

    $lowerRel = $RelativePath.ToLowerInvariant()
    $ext = [IO.Path]::GetExtension($FileName).ToLowerInvariant()
    if ($lowerRel -match '^runtimes/doubao/') {
        if ($script:DoubaoExcludedExtensions -contains $ext) {
            return 'doubao-excluded-file'
        }
    }
    return $null
}

function Test-PeHasClrHeader {
    <#
      Inspects PE32 / PE32+ headers (read-only, bounded offset seeks only) for a
      non-zero COM Descriptor (CLR Runtime) data directory (index 14).
      Never reads or outputs arbitrary file contents.
    #>
    param([Parameter(Mandatory = $true)][string]$FilePath)

    $blockedAttrs = (
        [IO.FileAttributes]::ReparsePoint -bor
        [IO.FileAttributes]::Directory -bor
        [IO.FileAttributes]::Device -bor
        [IO.FileAttributes]::Offline
    )
    $preAttrs = [IO.File]::GetAttributes($FilePath)
    if (($preAttrs -band $blockedAttrs) -ne 0) {
        throw "Refusing to inspect non-regular or reparse point binary: $(Format-SafeDiagnosticText -Text $FilePath)"
    }

    $stream = [IO.File]::Open($FilePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $reader = [IO.BinaryReader]::new($stream, [Text.Encoding]::ASCII, $true)
        try {
            [int64]$length = $stream.Length
            if ($length -lt 0x40L) {
                return $false
            }
            $stream.Position = 0L
            if ($reader.ReadUInt16() -ne 0x5A4D) {
                return $false
            }
            $stream.Position = 0x3CL
            [int64]$peOffset = [int64]$reader.ReadInt32()
            if ($peOffset -lt 0L -or ($peOffset + 24L) -gt $length) {
                return $false
            }
            $stream.Position = $peOffset
            if ($reader.ReadUInt32() -ne 0x00004550) {
                return $false
            }
            $stream.Position = $peOffset + 20L
            [int64]$optionalSize = [int64]$reader.ReadUInt16()
            [int64]$optionalOffset = $peOffset + 24L
            if ($optionalSize -lt 2L -or ($optionalOffset + $optionalSize) -gt $length) {
                return $false
            }
            $stream.Position = $optionalOffset
            $magic = $reader.ReadUInt16()
            if ($magic -eq 0x010B) {
                if ($optionalSize -lt 216L) {
                    return $false
                }
                [int64]$numDirOffset = $optionalOffset + 92L
                [int64]$comDirOffset = $optionalOffset + 96L + (14L * 8L)
            }
            elseif ($magic -eq 0x020B) {
                if ($optionalSize -lt 232L) {
                    return $false
                }
                [int64]$numDirOffset = $optionalOffset + 108L
                [int64]$comDirOffset = $optionalOffset + 112L + (14L * 8L)
            }
            else {
                return $false
            }
            $stream.Position = $numDirOffset
            if ($reader.ReadUInt32() -lt 15) {
                return $false
            }
            $stream.Position = $comDirOffset
            $comRva = $reader.ReadUInt32()
            $comSize = $reader.ReadUInt32()
            return ($comRva -ne 0 -or $comSize -ne 0)
        }
        finally {
            $reader.Dispose()
        }
    }
    finally {
        $stream.Dispose()
    }
}

function Assert-OfflineRuntime {
    <#
    .SYNOPSIS
      Verifies that $Root contains a clean, reparse-free, secret-free, zero-.NET
      offline runtime payload matching scripts/stage-tool-runtimes.ps1.
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)]
        [AllowEmptyString()]
        [string]$Root
    )

    $rootFull = Resolve-AndAssertSafeRoot -Path $Root
    $rootPrefix = $rootFull + [IO.Path]::DirectorySeparatorChar

    $state = @{
        Issues      = [Collections.Generic.List[string]]::new()
        TotalIssues = 0
        Capped      = $false
    }

    $seenDirs = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $fileLengths = [Collections.Generic.Dictionary[string, int64]]::new([StringComparer]::Ordinal)
    $componentCounts = [ordered]@{
        'Runtimes/Python312'         = 0
        'Runtimes/Doubao/.venv'      = 0
        'Runtimes/Doubao/mcp_server' = 0
        'Runtimes/Doubao/planner'    = 0
        'Runtimes/Doubao/tool_server' = 0
        'Runtimes/SmartBird'         = 0
        'Tools/AndroidPlatformTools' = 0
    }
    $componentPrefixes = @($componentCounts.Keys)

    $enumOptions = [IO.EnumerationOptions]::new()
    $enumOptions.AttributesToSkip = [IO.FileAttributes]::None
    $enumOptions.IgnoreInaccessible = $false
    $enumOptions.RecurseSubdirectories = $false
    $enumOptions.ReturnSpecialDirectories = $false

    $stack = [Collections.Generic.Stack[object]]::new()
    $stack.Push([pscustomobject]@{
        FullPath = $rootFull
        Relative = ''
        Depth    = 0
    })

    $entryCount = 0
    $abortedByLimit = $false
    $blockedFileAttrs = [IO.FileAttributes]::Device -bor [IO.FileAttributes]::Offline

    while ($stack.Count -gt 0) {
        if ($state.Capped) {
            break
        }
        $current = $stack.Pop()
        $dirRel = [string]$current.Relative
        $dirDepth = [int]$current.Depth

        if ($dirDepth -gt $script:MaxTraversalDepth) {
            Add-LayoutIssue -State $state -Message "Maximum directory depth ($($script:MaxTraversalDepth)) exceeded at: $dirRel"
            $abortedByLimit = $true
            break
        }

        $hasAllowlist = $script:ContainerAllowlists.ContainsKey($dirRel)
        $allowedNames = if ($hasAllowlist) { $script:ContainerAllowlists[$dirRel] } else { $null }
        $siblingNamesLower = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)

        $dirInfo = [IO.DirectoryInfo]::new([string]$current.FullPath)
        try {
            $entries = $dirInfo.EnumerateFileSystemInfos('*', $enumOptions)
            foreach ($entry in $entries) {
                $entryCount++
                if ($entryCount -gt $script:MaxTraversalEntries) {
                    Add-LayoutIssue -State $state -Message "Maximum entry limit ($($script:MaxTraversalEntries)) exceeded while scanning runtime payload."
                    $abortedByLimit = $true
                    break
                }
                if ($state.Capped) {
                    break
                }

                $entryName = $entry.Name
                $entryFull = $entry.FullName
                $entryRel = if ([string]::IsNullOrEmpty($dirRel)) { $entryName } else { "$dirRel/$entryName" }

                if (-not $entryFull.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                    Add-LayoutIssue -State $state -Message "Entry escapes runtime root: $entryRel"
                    continue
                }

                $attrs = $entry.Attributes
                $isReparse = ($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0
                $isDir = ($attrs -band [IO.FileAttributes]::Directory) -ne 0

                if (-not $siblingNamesLower.Add($entryName)) {
                    Add-LayoutIssue -State $state -Message "Case-ambiguous sibling entry: $entryRel"
                }

                if ($isReparse) {
                    Add-LayoutIssue -State $state -Message "Reparse point forbidden: $entryRel"
                    continue
                }

                if ($hasAllowlist) {
                    $isAllowed = $false
                    foreach ($allowed in $allowedNames) {
                        if ($allowed.Equals($entryName, [StringComparison]::Ordinal)) {
                            $isAllowed = $true
                            break
                        }
                    }
                    if (-not $isAllowed) {
                        $dnRule = if ($isDir) { Get-DotNetDirectoryViolation -DirName $entryName -RelativePath $entryRel } else { Get-DotNetFileViolation -FileName $entryName }
                        $secRule = if ($isDir) { Get-SensitiveDirectoryViolation -DirName $entryName -RelativePath $entryRel } else { Get-SensitiveFileViolation -FileName $entryName -RelativePath $entryRel }
                        if ($null -ne $dnRule) {
                            Add-LayoutIssue -State $state -Message "Forbidden .NET entry ($dnRule) outside allowlist: $entryRel"
                        }
                        elseif ($null -ne $secRule) {
                            Add-LayoutIssue -State $state -Message "Forbidden secret/token entry ($secRule) outside allowlist: $entryRel"
                        }
                        else {
                            Add-LayoutIssue -State $state -Message "Unexpected entry: $entryRel"
                        }
                        continue
                    }
                    if (-not $isDir) {
                        Add-LayoutIssue -State $state -Message "Expected directory but found file: $entryRel"
                        continue
                    }
                }

                if ($isDir) {
                    $dnDirRule = Get-DotNetDirectoryViolation -DirName $entryName -RelativePath $entryRel
                    if ($null -ne $dnDirRule) {
                        Add-LayoutIssue -State $state -Message "Forbidden .NET directory ($dnDirRule): $entryRel"
                        continue
                    }
                    $secDirRule = Get-SensitiveDirectoryViolation -DirName $entryName -RelativePath $entryRel
                    if ($null -ne $secDirRule) {
                        Add-LayoutIssue -State $state -Message "Forbidden secret/token directory ($secDirRule): $entryRel"
                        continue
                    }
                    $resDirRule = Get-StagingResidueDirectoryViolation -DirName $entryName -RelativePath $entryRel
                    if ($null -ne $resDirRule) {
                        Add-LayoutIssue -State $state -Message "Forbidden staging residue directory ($resDirRule): $entryRel"
                        continue
                    }

                    [void]$seenDirs.Add($entryRel)
                    $stack.Push([pscustomobject]@{
                        FullPath = $entryFull
                        Relative = $entryRel
                        Depth    = $dirDepth + 1
                    })
                    continue
                }

                if (($attrs -band $blockedFileAttrs) -ne 0) {
                    Add-LayoutIssue -State $state -Message "Non-regular file forbidden: $entryRel"
                    continue
                }
                if (-not ($entry -is [IO.FileInfo])) {
                    Add-LayoutIssue -State $state -Message "Unsupported filesystem entry type: $entryRel"
                    continue
                }

                $dnFileRule = Get-DotNetFileViolation -FileName $entryName
                if ($null -ne $dnFileRule) {
                    Add-LayoutIssue -State $state -Message "Forbidden .NET file ($dnFileRule): $entryRel"
                }

                $secFileRule = Get-SensitiveFileViolation -FileName $entryName -RelativePath $entryRel
                if ($null -ne $secFileRule) {
                    Add-LayoutIssue -State $state -Message "Forbidden secret/token file ($secFileRule): $entryRel"
                }

                $resFileRule = Get-StagingResidueFileViolation -FileName $entryName -RelativePath $entryRel
                if ($null -ne $resFileRule) {
                    Add-LayoutIssue -State $state -Message "Forbidden staging residue file ($resFileRule): $entryRel"
                }

                $ext = [IO.Path]::GetExtension($entryName).ToLowerInvariant()
                if ($script:PeExtensions -contains $ext) {
                    try {
                        if (Test-PeHasClrHeader -FilePath $entryFull) {
                            Add-LayoutIssue -State $state -Message "Managed .NET PE binary forbidden (CLR header present): $entryRel"
                        }
                    }
                    catch {
                        Add-LayoutIssue -State $state -Message "Failed to inspect PE header safely: $entryRel"
                    }
                }

                $fileLengths[$entryRel] = [int64]$entry.Length
                foreach ($comp in $componentPrefixes) {
                    if ($entryRel.StartsWith("$comp/", [StringComparison]::Ordinal)) {
                        $componentCounts[$comp] = [int]$componentCounts[$comp] + 1
                        break
                    }
                }
            }
        }
        catch {
            $label = if ([string]::IsNullOrEmpty($dirRel)) { '<root>' } else { $dirRel }
            Add-LayoutIssue -State $state -Message "Cannot enumerate directory: $label"
        }

        if ($abortedByLimit) {
            break
        }
    }

    if (-not $abortedByLimit -and -not $state.Capped) {
        foreach ($reqDir in $script:RequiredDirectories) {
            if ($state.Capped) {
                break
            }
            if (-not $seenDirs.Contains($reqDir)) {
                if ($fileLengths.ContainsKey($reqDir)) {
                    Add-LayoutIssue -State $state -Message "Required directory path is a file: $reqDir"
                }
                else {
                    Add-LayoutIssue -State $state -Message "Missing required directory: $reqDir"
                }
            }
        }

        foreach ($req in $script:RequiredFiles) {
            if ($state.Capped) {
                break
            }
            $reqPath = [string]$req.Path
            $owner = [string]$req.Owner
            $allowEmpty = [bool]$req.AllowEmpty
            if (-not $seenDirs.Contains($owner)) {
                continue
            }
            if (-not $fileLengths.ContainsKey($reqPath)) {
                if ($seenDirs.Contains($reqPath)) {
                    Add-LayoutIssue -State $state -Message "Required file path is a directory: $reqPath"
                }
                else {
                    Add-LayoutIssue -State $state -Message "Missing required file: $reqPath"
                }
            }
            elseif (-not $allowEmpty -and $fileLengths[$reqPath] -le 0L) {
                Add-LayoutIssue -State $state -Message "Required file is empty: $reqPath"
            }
        }
    }

    if ($state.TotalIssues -gt 0) {
        throw (Format-BoundedIssueSummary -State $state -RootLabel $rootFull)
    }

    return [pscustomobject]@{
        ok                    = $true
        root                  = Format-SafeDiagnosticText -Text $rootFull
        fileCount             = $fileLengths.Count
        requiredDirsVerified  = $script:RequiredDirectories.Count
        requiredFilesVerified = $script:RequiredFiles.Count
        componentFileCounts   = [pscustomobject]$componentCounts
    }
}

function New-SyntheticNativePeBytes {
    param([switch]$WithClrHeader)

    $bytes = [byte[]]::new(512)
    # DOS header magic 'MZ' and e_lfanew = 0x40
    $bytes[0x00] = 0x4D
    $bytes[0x01] = 0x5A
    $bytes[0x3C] = 0x40
    # PE signature 'PE\0\0'
    $bytes[0x40] = 0x50
    $bytes[0x41] = 0x45
    # COFF SizeOfOptionalHeader = 0xF0 (240)
    $bytes[0x54] = 0xF0
    # PE32+ optional header magic = 0x020B
    $bytes[0x58] = 0x0B
    $bytes[0x59] = 0x02
    # NumberOfRvaAndSizes = 16 at optional + 108 (0xC4)
    $bytes[0xC4] = 0x10
    if ($WithClrHeader) {
        # DataDirectory[14] (COM descriptor) at optional + 112 + 14*8 (0x138)
        $bytes[0x138] = 0x08
        $bytes[0x139] = 0x20
        $bytes[0x13C] = 0x48
    }
    return $bytes
}

function Write-SyntheticTextFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [string]$Content = 'synthetic-fixture'
    )

    $parent = [IO.Path]::GetDirectoryName($Path)
    if (-not [string]::IsNullOrEmpty($parent)) {
        [void][IO.Directory]::CreateDirectory($parent)
    }
    [IO.File]::WriteAllText($Path, $Content, [Text.UTF8Encoding]::new($false))
}

function Write-SyntheticBinaryFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][byte[]]$Bytes
    )

    $parent = [IO.Path]::GetDirectoryName($Path)
    if (-not [string]::IsNullOrEmpty($parent)) {
        [void][IO.Directory]::CreateDirectory($parent)
    }
    [IO.File]::WriteAllBytes($Path, $Bytes)
}

function New-SyntheticCleanPayload {
    param([Parameter(Mandatory = $true)][string]$PayloadRoot)

    $utf8NoBom = [Text.UTF8Encoding]::new($false)
    foreach ($reqDir in $script:RequiredDirectories) {
        $dirPath = [IO.Path]::Combine($PayloadRoot, $reqDir.Replace('/', [IO.Path]::DirectorySeparatorChar))
        [void][IO.Directory]::CreateDirectory($dirPath)
    }
    $nativePe = New-SyntheticNativePeBytes
    foreach ($req in $script:RequiredFiles) {
        $rel = [string]$req.Path
        $filePath = [IO.Path]::Combine($PayloadRoot, $rel.Replace('/', [IO.Path]::DirectorySeparatorChar))
        if ([bool]$req.AllowEmpty) {
            Write-SyntheticTextFile -Path $filePath -Content ''
        }
        elseif ($rel.EndsWith('.exe', [StringComparison]::OrdinalIgnoreCase) -or
            $rel.EndsWith('.dll', [StringComparison]::OrdinalIgnoreCase)) {
            Write-SyntheticBinaryFile -Path $filePath -Bytes $nativePe
        }
        else {
            $parent = [IO.Path]::GetDirectoryName($filePath)
            [void][IO.Directory]::CreateDirectory($parent)
            [IO.File]::WriteAllText($filePath, "# synthetic $rel`n", $utf8NoBom)
        }
    }
}

function Get-TreeSnapshot {
    param([Parameter(Mandatory = $true)][string]$PayloadRoot)

    $rootFull = Get-NormalizedNonRootTrimmed -Path ([IO.Path]::GetFullPath($PayloadRoot))
    $enumOptions = [IO.EnumerationOptions]::new()
    $enumOptions.AttributesToSkip = [IO.FileAttributes]::None
    $enumOptions.IgnoreInaccessible = $false
    $enumOptions.RecurseSubdirectories = $false
    $enumOptions.ReturnSpecialDirectories = $false

    $records = [Collections.Generic.List[string]]::new()
    $stack = [Collections.Generic.Stack[object]]::new()
    $stack.Push([pscustomobject]@{ FullPath = $rootFull; Relative = '' })
    $seen = 0

    while ($stack.Count -gt 0) {
        $cur = $stack.Pop()
        $dirInfo = [IO.DirectoryInfo]::new([string]$cur.FullPath)
        foreach ($entry in $dirInfo.EnumerateFileSystemInfos('*', $enumOptions)) {
            $seen++
            if ($seen -gt $script:MaxCleanupEntries) {
                throw 'Self-test snapshot exceeded entry bound.'
            }
            $rel = if ([string]::IsNullOrEmpty($cur.Relative)) { $entry.Name } else { "$($cur.Relative)/$($entry.Name)" }
            $attrs = $entry.Attributes
            if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                $records.Add("L:$rel")
            }
            elseif (($attrs -band [IO.FileAttributes]::Directory) -ne 0) {
                $records.Add("D:$rel")
                $stack.Push([pscustomobject]@{ FullPath = $entry.FullName; Relative = $rel })
            }
            else {
                $len = if ($entry -is [IO.FileInfo]) { $entry.Length } else { -1 }
                $records.Add("F:$rel|$len|$($entry.LastWriteTimeUtc.Ticks)")
            }
        }
    }
    $records.Sort([StringComparer]::Ordinal)
    return ($records -join "`n")
}

function Remove-OwnedSelfTestTempDir {
    param([Parameter(Mandatory = $true)][string]$TempDir)

    $tempBase = Get-NormalizedNonRootTrimmed -Path ([IO.Path]::GetFullPath([IO.Path]::GetTempPath()))
    $dirFull = Get-NormalizedNonRootTrimmed -Path ([IO.Path]::GetFullPath($TempDir))
    $actualParent = Get-NormalizedNonRootTrimmed -Path ([IO.Path]::GetDirectoryName($dirFull))
    $leaf = [IO.Path]::GetFileName($dirFull)

    if (-not $actualParent.Equals($tempBase, [StringComparison]::OrdinalIgnoreCase) -or
        $leaf -notmatch '^\.mpt-rtcheck-[0-9a-f]{32}$') {
        throw "Refusing to delete unowned temp directory: $(Format-SafeDiagnosticText -Text $dirFull)"
    }
    $rootAttrs = Get-EntryAttributesOrNull -Path $dirFull
    if ($null -eq $rootAttrs) {
        return
    }
    if (($rootAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        throw "Refusing to recurse into reparse point temp root: $(Format-SafeDiagnosticText -Text $dirFull)"
    }

    $enumOptions = [IO.EnumerationOptions]::new()
    $enumOptions.AttributesToSkip = [IO.FileAttributes]::None
    $enumOptions.IgnoreInaccessible = $false
    $enumOptions.RecurseSubdirectories = $false
    $enumOptions.ReturnSpecialDirectories = $false

    $stack = [Collections.Generic.Stack[string]]::new()
    $dirsPostOrder = [Collections.Generic.List[string]]::new()
    $filesToDelete = [Collections.Generic.List[string]]::new()
    $linksToDelete = [Collections.Generic.List[object]]::new()
    $stack.Push($dirFull)
    $visited = 0

    while ($stack.Count -gt 0) {
        $current = $stack.Pop()
        $dirsPostOrder.Add($current)
        $dirInfo = [IO.DirectoryInfo]::new($current)
        foreach ($entry in $dirInfo.EnumerateFileSystemInfos('*', $enumOptions)) {
            $visited++
            if ($visited -gt $script:MaxCleanupEntries) {
                throw 'Self-test cleanup exceeded bounded entry limit.'
            }
            $attrs = $entry.Attributes
            if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                $linksToDelete.Add([pscustomobject]@{
                    Path  = $entry.FullName
                    IsDir = (($attrs -band [IO.FileAttributes]::Directory) -ne 0)
                })
            }
            elseif (($attrs -band [IO.FileAttributes]::Directory) -ne 0) {
                $stack.Push($entry.FullName)
            }
            else {
                $filesToDelete.Add($entry.FullName)
            }
        }
    }

    foreach ($link in $linksToDelete) {
        if ($link.IsDir) {
            [IO.Directory]::Delete([string]$link.Path, $false)
        }
        else {
            [IO.File]::Delete([string]$link.Path)
        }
    }
    foreach ($filePath in $filesToDelete) {
        try {
            $fAttrs = [IO.File]::GetAttributes($filePath)
            if (($fAttrs -band [IO.FileAttributes]::ReadOnly) -ne 0) {
                [IO.File]::SetAttributes($filePath, ($fAttrs -band (-bnot [IO.FileAttributes]::ReadOnly)))
            }
        }
        catch { }
        [IO.File]::Delete($filePath)
    }
    for ($i = $dirsPostOrder.Count - 1; $i -ge 0; $i--) {
        [IO.Directory]::Delete($dirsPostOrder[$i], $false)
    }
}

function New-DirectoryLinkForSelfTest {
    param(
        [Parameter(Mandatory = $true)][string]$LinkPath,
        [Parameter(Mandatory = $true)][string]$TargetPath
    )

    if ($IsWindows) {
        $null = New-Item -ItemType Junction -Path $LinkPath -Value $TargetPath -ErrorAction Stop
    }
    else {
        $null = [IO.Directory]::CreateSymbolicLink($LinkPath, $TargetPath)
    }
}

function Assert-TestCondition {
    param(
        [Parameter(Mandatory = $true)][bool]$Condition,
        [Parameter(Mandatory = $true)][string]$Message
    )

    if (-not $Condition) {
        throw "Self-test assertion failed: $Message"
    }
}

function Invoke-ExpectRejection {
    param(
        [Parameter(Mandatory = $true)][AllowEmptyString()][string]$PathToValidate,
        [string[]]$ExpectedSubstrings = @(),
        [string[]]$ForbiddenSubstrings = @()
    )

    $caught = $null
    try {
        $null = Assert-OfflineRuntime -Root $PathToValidate
    }
    catch {
        $caught = $_.Exception.Message
    }
    Assert-TestCondition -Condition (-not [string]::IsNullOrEmpty($caught)) -Message "Expected rejection for '$PathToValidate'."
    Assert-TestCondition -Condition ($caught.Length -le $script:MaxSummaryChars) -Message "Diagnostic exceeded MaxSummaryChars ($($caught.Length))."
    foreach ($needle in $ExpectedSubstrings) {
        Assert-TestCondition -Condition ($caught.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -ge 0) `
            -Message "Expected diagnostic to contain '$needle'."
    }
    foreach ($secret in $ForbiddenSubstrings) {
        Assert-TestCondition -Condition ($caught.IndexOf($secret, [StringComparison]::Ordinal) -lt 0) `
            -Message 'Diagnostic leaked forbidden secret content.'
    }
    return $caught
}

function Invoke-OfflineRuntimeSelfTest {
    $tempBase = Get-NormalizedNonRootTrimmed -Path ([IO.Path]::GetFullPath([IO.Path]::GetTempPath()))
    # Ensure temp root has no reparse point before running synthetic reparse assertions.
    $null = Resolve-AndAssertSafeRoot -Path $tempBase

    $sessionDir = [IO.Path]::Combine($tempBase, '.mpt-rtcheck-' + [Guid]::NewGuid().ToString('N'))
    [void][IO.Directory]::CreateDirectory($sessionDir)

    $results = [Collections.Generic.List[object]]::new()
    $sentinel = 'SYNTHETIC_SENTINEL_DO_NOT_LEAK_9F3A'

    try {
        $cases = @(
            @{
                Name = 'Assert-OfflineRuntime'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-valid')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    $before = Get-TreeSnapshot -PayloadRoot $payload
                    $report = Assert-OfflineRuntime -Root $payload
                    $after = Get-TreeSnapshot -PayloadRoot $payload
                    Assert-TestCondition -Condition ($report.ok -eq $true) -Message 'Expected ok=true.'
                    Assert-TestCondition -Condition ($report.requiredDirsVerified -eq 11) -Message 'Expected 11 required dirs.'
                    Assert-TestCondition -Condition ($report.requiredFilesVerified -eq 25) -Message 'Expected 25 required files.'
                    Assert-TestCondition -Condition ($report.fileCount -eq 25) -Message 'Expected exactly 25 files.'
                    Assert-TestCondition -Condition ($before -ceq $after) -Message 'Validation mutated clean fixture.'
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-AllowsSecretsPyAndExampleFiles'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-allowed-names')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/secrets.py')) -Content '# stdlib'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/site-packages/demo_pkg/secrets.py')) -Content '# pkg'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/site-packages/demo_pkg/__pycache__/secrets.cpython-312.pyc')) -Content 'pyc'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/site-packages/certifi/cacert.pem')) -Content '# public ca'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/.venv/Lib/site-packages/demo_pkg/secrets.py')) -Content '# venv pkg'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/.venv/Lib/site-packages/demo_pkg/token.py')) -Content '# venv token module'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/.env.example')) -Content 'KEY='
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/secrets.example.json')) -Content '{}'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/planner/config.toml.sample')) -Content ''
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/mcp_server/api-token.template.txt')) -Content ''
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/SmartBird/secrets.json.example')) -Content '{}'
                    $report = Assert-OfflineRuntime -Root $payload
                    Assert-TestCondition -Condition ($report.ok -eq $true) -Message 'Expected legitimate secrets.py/example files to pass.'
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsUnexpectedContainers'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-unexpected')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'extra.txt')) -Content 'x'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/README.dev-placeholder.txt')) -Content 'x'
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/ExtraRuntime'))
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/Doubao/logs'))
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Tools/OtherTool'))
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'extra.txt',
                        'Runtimes/README.dev-placeholder.txt',
                        'Runtimes/ExtraRuntime',
                        'Runtimes/Doubao/logs',
                        'Tools/OtherTool'
                    )
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsMissingAndEmptyRequiredItems'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-missing')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    [IO.File]::Delete([IO.Path]::Combine($payload, 'Tools/AndroidPlatformTools/AdbWinUsbApi.dll'))
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/config.toml')) -Content ''
                    [IO.Directory]::Delete([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/site-packages'), $false)
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'Missing required file: Tools/AndroidPlatformTools/AdbWinUsbApi.dll',
                        'Required file is empty: Runtimes/Doubao/tool_server/config.toml',
                        'Missing required directory: Runtimes/Python312/Lib/site-packages'
                    )
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsSecretsAndTokensWithoutLeaking'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-secrets')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/http.token')) -Content $sentinel
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/.env')) -Content "API_KEY=$sentinel"
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/planner/secrets.json')) -Content "{""k"":""$sentinel""}"
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/Lib/site-packages/demo_pkg/private.key')) -Content $sentinel
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/mcp_server/server.pem')) -Content $sentinel
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/SmartBird/credentials.json')) -Content "{""c"":""$sentinel""}"
                    $before = Get-TreeSnapshot -PayloadRoot $payload
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'Runtimes/Doubao/tool_server/http.token',
                        'Runtimes/Doubao/tool_server/.env',
                        'Runtimes/Doubao/planner/secrets.json',
                        'Runtimes/Python312/Lib/site-packages/demo_pkg/private.key',
                        'Runtimes/Doubao/mcp_server/server.pem',
                        'Runtimes/SmartBird/credentials.json'
                    ) -ForbiddenSubstrings @($sentinel)
                    $after = Get-TreeSnapshot -PayloadRoot $payload
                    Assert-TestCondition -Condition ($before -ceq $after) -Message 'Validation mutated failing secret fixture.'
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsDotNetArtifactsAndClrPe'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-dotnet')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Python312/hostfxr.dll')) -Content 'stub'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/app.runtimeconfig.json')) -Content '{}'
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/SmartBird/MyPowerTools.Core.dll')) -Content 'stub'
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/Doubao/planner/shared/Microsoft.NETCore.App'))
                    Write-SyntheticBinaryFile -Path ([IO.Path]::Combine($payload, 'Tools/AndroidPlatformTools/managed_helper.exe')) -Bytes (New-SyntheticNativePeBytes -WithClrHeader)
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'Runtimes/Python312/hostfxr.dll',
                        'Runtimes/Doubao/tool_server/app.runtimeconfig.json',
                        'Runtimes/SmartBird/MyPowerTools.Core.dll',
                        'Runtimes/Doubao/planner/shared/Microsoft.NETCore.App',
                        'CLR header present',
                        'Tools/AndroidPlatformTools/managed_helper.exe'
                    )
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsStagingResidue'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-residue')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/.venv'))
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/Doubao/planner/__pycache__'))
                    Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, 'Runtimes/Doubao/mcp_server/run.log')) -Content 'log'
                    [void][IO.Directory]::CreateDirectory([IO.Path]::Combine($payload, 'Runtimes/SmartBird/.git'))
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'Runtimes/Doubao/tool_server/.venv',
                        'Runtimes/Doubao/planner/__pycache__',
                        'Runtimes/Doubao/mcp_server/run.log',
                        'Runtimes/SmartBird/.git'
                    )
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsReparseInsideAndAncestors'
                Body = {
                    $reparseRoot = [IO.Path]::Combine($sessionDir, 'case-reparse')
                    $realParent = [IO.Path]::Combine($reparseRoot, 'real-parent')
                    $payload = [IO.Path]::Combine($realParent, 'payload')
                    $targetDir = [IO.Path]::Combine($reparseRoot, 'outside-target')
                    $targetSentinel = [IO.Path]::Combine($targetDir, 'outside-secret.token')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    Write-SyntheticTextFile -Path $targetSentinel -Content $sentinel

                    $insideLink = [IO.Path]::Combine($payload, 'Runtimes/Doubao/tool_server/linked_dir')
                    New-DirectoryLinkForSelfTest -LinkPath $insideLink -TargetPath $targetDir
                    try {
                        $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                            'Reparse point forbidden',
                            'linked_dir'
                        ) -ForbiddenSubstrings @('outside-secret.token', $sentinel)
                    }
                    finally {
                        if ($null -ne (Get-EntryAttributesOrNull -Path $insideLink)) {
                            [IO.Directory]::Delete($insideLink, $false)
                        }
                    }
                    Assert-TestCondition -Condition ([IO.File]::Exists($targetSentinel)) -Message 'Unlinking inside reparse touched target sentinel.'

                    $ancestorLink = [IO.Path]::Combine($reparseRoot, 'linked-parent')
                    New-DirectoryLinkForSelfTest -LinkPath $ancestorLink -TargetPath $realParent
                    try {
                        $viaAncestor = [IO.Path]::Combine($ancestorLink, 'payload')
                        $null = Invoke-ExpectRejection -PathToValidate $viaAncestor -ExpectedSubstrings @('reparse point')
                        $viaDotDot = "$ancestorLink$([IO.Path]::DirectorySeparatorChar)..$([IO.Path]::DirectorySeparatorChar)real-parent$([IO.Path]::DirectorySeparatorChar)payload"
                        $null = Invoke-ExpectRejection -PathToValidate $viaDotDot -ExpectedSubstrings @('reparse point')
                    }
                    finally {
                        if ($null -ne (Get-EntryAttributesOrNull -Path $ancestorLink)) {
                            [IO.Directory]::Delete($ancestorLink, $false)
                        }
                    }
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-RejectsUnsafeRootPaths'
                Body = {
                    $null = Invoke-ExpectRejection -PathToValidate ''
                    $null = Invoke-ExpectRejection -PathToValidate '   '
                    $null = Invoke-ExpectRejection -PathToValidate ([IO.Path]::GetPathRoot($tempBase))
                    $null = Invoke-ExpectRejection -PathToValidate ([IO.Path]::Combine($sessionDir, 'does-not-exist'))
                    $null = Invoke-ExpectRejection -PathToValidate "bad`0root"
                    if ($IsWindows) {
                        $null = Invoke-ExpectRejection -PathToValidate '\\.\pipe\mpt-test'
                        $null = Invoke-ExpectRejection -PathToValidate 'C:relative'
                        $null = Invoke-ExpectRejection -PathToValidate 'C:\mpt-test:stream'
                        $null = Invoke-ExpectRejection -PathToValidate 'C:\mpt-test\trailing.'
                    }
                }
            }
            @{
                Name = 'Assert-OfflineRuntime-BoundsDiagnostics'
                Body = {
                    $payload = [IO.Path]::Combine($sessionDir, 'case-bounded')
                    New-SyntheticCleanPayload -PayloadRoot $payload
                    for ($i = 1; $i -le 40; $i++) {
                        $name = 'unexpected-{0:D2}.txt' -f $i
                        Write-SyntheticTextFile -Path ([IO.Path]::Combine($payload, $name)) -Content 'x'
                    }
                    $null = Invoke-ExpectRejection -PathToValidate $payload -ExpectedSubstrings @(
                        'diagnostics capped at',
                        'more than 25 issue(s)'
                    )
                }
            }
        )

        foreach ($case in $cases) {
            try {
                & $case.Body
                $results.Add([pscustomobject]@{
                    name   = [string]$case.Name
                    passed = $true
                })
            }
            catch {
                $results.Add([pscustomobject]@{
                    name   = [string]$case.Name
                    passed = $false
                    error  = Format-SafeDiagnosticText -Text $_.Exception.Message -MaxChars 512
                })
            }
        }
    }
    finally {
        Remove-OwnedSelfTestTempDir -TempDir $sessionDir
    }

    $failed = @($results | Where-Object { -not $_.passed })
    $summary = [pscustomobject]@{
        ok     = ($failed.Count -eq 0)
        total  = $results.Count
        passed = ($results.Count - $failed.Count)
        failed = $failed.Count
        cases  = $results.ToArray()
    }
    if ($failed.Count -gt 0) {
        $failedLines = @($failed | ForEach-Object { "  - $($_.name): $($_.error)" }) -join "`n"
        throw "Offline runtime self-test failed ($($failed.Count)/$($results.Count)):`n$failedLines"
    }
    return $summary
}

if ($PSCmdlet.ParameterSetName -eq 'SelfTest') {
    Invoke-OfflineRuntimeSelfTest | ConvertTo-Json -Depth 5
}
else {
    Assert-OfflineRuntime -Root $Root | ConvertTo-Json -Depth 5
}
