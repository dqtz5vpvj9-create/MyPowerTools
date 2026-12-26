#Requires -Version 7.0
<#
.SYNOPSIS
  Stages a Rust-native MyPowerTools Windows release layout with strict zero-.NET enforcement.

.DESCRIPTION
  Takes a directory containing compiled Rust Windows binaries and produces a clean,
  flat layout root with the 9 required native executables:
    MyPowerTools.exe, mpt-core.exe, mpt.exe, mpt-broker.exe,
    mpt-remap.exe, mpt-transfer-mcp.exe, mpt-web.exe, mpt-updater.exe,
    mpt-maintenance.exe
  Optional executables listed in layout-spec.json (such as mpt-capture.exe) are
  staged and verified ONLY when present in BinaryDir. When -MaintenancePackage is
  supplied, validates its fixed MPTMNT01 envelope against the simultaneously staged
  mpt-maintenance.exe and stages it as mpt-maintenance.pkg.

  Strictly rejects any .NET runtime directory, hostfxr/coreclr/clrjit binary,
  *.runtimeconfig.json, *.deps.json, MyPowerTools.*.dll, or PE executable containing
  a CLR COM descriptor header.

  Performs NO live downloads, NO installs, and NO cryptographic signing. When
  -AllowUnsigned is supplied, emits an unsigned channel-<channel>.json for local
  verification only.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$BinaryDir,
    [Parameter(Mandatory = $true)][string]$OutputDir,
    [Parameter(Mandatory = $true)][ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+$')][string]$Version,
    [ValidateSet('stable', 'nightly', 'local')][string]$Channel = 'stable',
    [string]$Repository = 'https://github.com/dqtz5vpvj9-create/MyPowerTools',
    [string]$AssetsDir = '',
    [string]$PublicKeyFile = '',
    [string]$MaintenancePackage = '',
    [switch]$CreateZip,
    [switch]$SkipManifest,
    [switch]$AllowUnsigned,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$specPath = Join-Path $PSScriptRoot 'layout-spec.json'
if (-not (Test-Path -LiteralPath $specPath -PathType Leaf)) {
    throw "Windows layout spec is missing: $specPath"
}
$spec = Get-Content -LiteralPath $specPath -Raw -Encoding UTF8 | ConvertFrom-Json
$requiredExecutables = @($spec.rootExecutables | ForEach-Object { [string]$_ })
$optionalExecutables = @()
if ($null -ne $spec.PSObject.Properties['optionalRootExecutables'] -and
    $null -ne $spec.optionalRootExecutables) {
    $optionalExecutables = @($spec.optionalRootExecutables | ForEach-Object { [string]$_ })
}
$forbiddenDirs = @($spec.forbiddenDotNetDirectories | ForEach-Object { [string]$_ })
$forbiddenPatterns = @($spec.forbiddenDotNetFilePatterns | ForEach-Object { [string]$_ })

$windowsReservedNames = @(
    'CON', 'PRN', 'AUX', 'NUL',
    'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9',
    'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9'
)

function Ensure-MptStagingNativeType {
    if (-not $IsWindows) {
        return $null
    }
    $existing = 'MptStagingNative' -as [type]
    if ($null -ne $existing) {
        return $existing
    }
    try {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class MptStagingNative
{
    private const uint FILE_SHARE_READ = 0x00000001;
    private const uint FILE_SHARE_WRITE = 0x00000002;
    private const uint FILE_SHARE_DELETE = 0x00000004;
    private const uint OPEN_EXISTING = 3;
    private const uint FILE_FLAG_BACKUP_SEMANTICS = 0x02000000;
    private const uint VOLUME_NAME_DOS = 0x00000000;

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern SafeFileHandle CreateFileW(
        string lpFileName,
        uint dwDesiredAccess,
        uint dwShareMode,
        IntPtr lpSecurityAttributes,
        uint dwCreationDisposition,
        uint dwFlagsAndAttributes,
        IntPtr hTemplateFile);

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern uint GetFinalPathNameByHandleW(
        SafeFileHandle hFile,
        StringBuilder lpszFilePath,
        uint cchFilePath,
        uint dwFlags);

    public static string TryGetFinalPath(string path)
    {
        if (string.IsNullOrEmpty(path))
        {
            return null;
        }
        string openPath = path;
        if (openPath.StartsWith(@"\\", StringComparison.Ordinal) &&
            !openPath.StartsWith(@"\\?\", StringComparison.Ordinal))
        {
            openPath = @"\\?\UNC\" + openPath.Substring(2);
        }
        else if (openPath.Length >= 248 &&
            !openPath.StartsWith(@"\\?\", StringComparison.Ordinal))
        {
            openPath = @"\\?\" + openPath;
        }
        using (SafeFileHandle handle = CreateFileW(
            openPath,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            IntPtr.Zero,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            IntPtr.Zero))
        {
            if (handle.IsInvalid)
            {
                return null;
            }
            StringBuilder buffer = new StringBuilder(512);
            uint len = GetFinalPathNameByHandleW(handle, buffer, (uint)buffer.Capacity, VOLUME_NAME_DOS);
            if (len == 0)
            {
                return null;
            }
            if (len >= buffer.Capacity)
            {
                buffer = new StringBuilder((int)len + 1);
                len = GetFinalPathNameByHandleW(handle, buffer, (uint)buffer.Capacity, VOLUME_NAME_DOS);
                if (len == 0 || len >= buffer.Capacity)
                {
                    return null;
                }
            }
            string finalPath = buffer.ToString();
            if (finalPath.StartsWith(@"\\?\UNC\", StringComparison.OrdinalIgnoreCase))
            {
                return @"\\" + finalPath.Substring(8);
            }
            if (finalPath.StartsWith(@"\\?\", StringComparison.OrdinalIgnoreCase))
            {
                return finalPath.Substring(4);
            }
            return finalPath;
        }
    }
}
'@ -ErrorAction Stop
        return ('MptStagingNative' -as [type])
    }
    catch {
        return $null
    }
}

function Assert-SafeSingleFileName {
    param(
        [Parameter(Mandatory = $true)][string]$Name,
        [Parameter(Mandatory = $true)][string]$Role
    )

    if ([string]::IsNullOrWhiteSpace($Name) -or $Name -eq '.' -or $Name -eq '..') {
        throw "Unsafe $Role filename: '$Name'"
    }
    if ($Name.IndexOf([char]0) -ge 0) {
        throw "Unsafe $Role filename (NUL byte): '$Name'"
    }
    foreach ($ch in $Name.ToCharArray()) {
        if ([int]$ch -lt 0x20) {
            throw "Unsafe $Role filename (control character): '$Name'"
        }
    }
    if ($Name.Contains('/') -or $Name.Contains('\') -or $Name.Contains(':')) {
        throw "Unsafe $Role filename (path separator or colon): '$Name'"
    }
    if ($Name.EndsWith('.') -or $Name.EndsWith(' ')) {
        throw "Unsafe $Role filename (trailing dot or space): '$Name'"
    }
    if ($Name.IndexOfAny([char[]]@('<', '>', '"', '|', '?', '*')) -ge 0) {
        throw "Unsafe $Role filename (invalid character): '$Name'"
    }
    $stem = ($Name -split '\.', 2)[0]
    foreach ($reserved in $windowsReservedNames) {
        if ($stem.Equals($reserved, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Unsafe $Role filename (reserved Windows device name): '$Name'"
        }
    }
}

function Resolve-FullPath {
    param([Parameter(Mandatory = $true)][string]$Path)

    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "Path must not be empty or whitespace."
    }
    if ($Path.IndexOf([char]0) -ge 0) {
        throw "Path must not contain NUL characters."
    }
    foreach ($ch in $Path.ToCharArray()) {
        if ([int]$ch -lt 0x20) {
            throw "Path must not contain control characters."
        }
    }

    $candidate = $Path
    $slashNorm = $candidate.Replace('/', '\')
    if ($slashNorm.StartsWith('\\.\', [StringComparison]::Ordinal)) {
        throw "Refusing device namespace path: $Path"
    }
    if ($slashNorm.StartsWith('\\?\UNC\', [StringComparison]::OrdinalIgnoreCase)) {
        $candidate = '\\' + $slashNorm.Substring(8)
    }
    elseif ($slashNorm.StartsWith('\\?\', [StringComparison]::Ordinal)) {
        $rest = $slashNorm.Substring(4)
        if ($rest -notmatch '^[A-Za-z]:[\\/]') {
            throw "Refusing unsupported extended-length device path: $Path"
        }
        $candidate = $rest
    }
    elseif ($IsWindows -and $candidate -match '^[A-Za-z]:(?![\\/])') {
        throw "Refusing drive-relative path: $Path"
    }

    if ($IsWindows) {
        $colonCheck = $candidate
        if ($candidate.Length -ge 2 -and $candidate[0] -match '[A-Za-z]' -and $candidate[1] -eq ':') {
            $colonCheck = $candidate.Substring(2)
        }
        if ($colonCheck.Contains(':')) {
            throw "Refusing path containing unexpected colon (alternate data stream): $Path"
        }
        foreach ($seg in ($candidate -split '[\\/]')) {
            if ([string]::IsNullOrEmpty($seg) -or $seg -eq '.' -or $seg -eq '..') {
                continue
            }
            if ($seg.Length -eq 2 -and $seg[0] -match '[A-Za-z]' -and $seg[1] -eq ':') {
                continue
            }
            if ($seg.EndsWith('.') -or $seg.EndsWith(' ')) {
                throw "Refusing path with trailing dot or space segment: $Path"
            }
        }
    }

    if ([IO.Path]::IsPathFullyQualified($candidate)) {
        $full = [IO.Path]::GetFullPath($candidate)
    }
    else {
        $baseDir = (Get-Location -PSProvider FileSystem).ProviderPath
        $full = [IO.Path]::GetFullPath($candidate, $baseDir)
    }

    $root = [IO.Path]::GetPathRoot($full)
    if (-not $full.Equals($root, [StringComparison]::OrdinalIgnoreCase)) {
        $full = $full.TrimEnd('\', '/')
    }
    return $full
}

function Test-IsFilesystemRoot {
    param([Parameter(Mandatory = $true)][string]$Path)

    $rawFull = [IO.Path]::GetFullPath($Path)
    $root = ([IO.Path]::GetPathRoot($rawFull)).TrimEnd('\', '/')
    $full = $rawFull.TrimEnd('\', '/')
    return $full.Equals($root, [StringComparison]::OrdinalIgnoreCase)
}

function Test-PathEqual {
    param(
        [Parameter(Mandatory = $true)][string]$Left,
        [Parameter(Mandatory = $true)][string]$Right
    )

    $l = $Left.TrimEnd('\', '/')
    $r = $Right.TrimEnd('\', '/')
    if ([string]::IsNullOrEmpty($l)) { $l = $Left }
    if ([string]::IsNullOrEmpty($r)) { $r = $Right }
    return $l.Equals($r, [StringComparison]::OrdinalIgnoreCase)
}

function Test-PathStrictlyInside {
    param(
        [Parameter(Mandatory = $true)][string]$Parent,
        [Parameter(Mandatory = $true)][string]$Child
    )

    $p = $Parent.TrimEnd('\', '/')
    $c = $Child.TrimEnd('\', '/')
    if ($p.Length -eq 0) {
        return ($c.Length -gt 0 -and $Child.StartsWith('/'))
    }
    if ($p.Length -eq 2 -and $p[1] -eq ':') {
        $drivePrefix = $p + [IO.Path]::DirectorySeparatorChar
        return ($c.Length -gt $p.Length -and $Child.StartsWith($drivePrefix, [StringComparison]::OrdinalIgnoreCase))
    }
    $prefixSlash = $p + '\'
    $prefixFwd = $p + '/'
    return (
        $Child.StartsWith($prefixSlash, [StringComparison]::OrdinalIgnoreCase) -or
        $Child.StartsWith($prefixFwd, [StringComparison]::OrdinalIgnoreCase)
    )
}

function Test-PathsOverlap {
    param(
        [Parameter(Mandatory = $true)][string]$PathA,
        [Parameter(Mandatory = $true)][string]$PathB
    )

    return (
        (Test-PathEqual -Left $PathA -Right $PathB) -or
        (Test-PathStrictlyInside -Parent $PathA -Child $PathB) -or
        (Test-PathStrictlyInside -Parent $PathB -Child $PathA)
    )
}

function Test-EntryExistsNoFollow {
    param([Parameter(Mandatory = $true)][string]$Path)

    if ([IO.File]::Exists($Path) -or [IO.Directory]::Exists($Path)) {
        return $true
    }
    try {
        $null = [IO.File]::GetAttributes($Path)
        return $true
    }
    catch [IO.FileNotFoundException] { return $false }
    catch [IO.DirectoryNotFoundException] { return $false }
    catch [UnauthorizedAccessException] { return $true }
    catch [IO.PathTooLongException] { throw }
    catch {
        $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
        return ($null -ne $item)
    }
}

function Test-IsReparsePoint {
    param([Parameter(Mandatory = $true)][string]$Path)

    try {
        $attrs = [IO.File]::GetAttributes($Path)
        return (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0)
    }
    catch {
        $item = Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue
        if ($null -eq $item) {
            return $false
        }
        return (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0)
    }
}

function Resolve-LinkTargetFallback {
    param([Parameter(Mandatory = $true)][string]$Path)

    $current = $Path
    for ($hop = 0; $hop -lt 32; $hop++) {
        $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
        if ($null -eq $item) {
            return $current
        }
        if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -eq 0) {
            return $current
        }
        $targetProp = $item.Target
        if ($targetProp -is [array]) {
            $target = if ($targetProp.Length -gt 0) { [string]$targetProp[0] } else { '' }
        }
        else {
            $target = [string]$targetProp
        }
        if ([string]::IsNullOrWhiteSpace($target)) {
            return $null
        }
        if ($target.StartsWith('\??\UNC\', [StringComparison]::OrdinalIgnoreCase)) {
            $target = '\\' + $target.Substring(8)
        }
        elseif ($target.StartsWith('\??\', [StringComparison]::Ordinal)) {
            $target = $target.Substring(4)
        }
        elseif (-not [IO.Path]::IsPathFullyQualified($target)) {
            $linkParent = Split-Path -Parent $current
            if ([string]::IsNullOrEmpty($linkParent)) {
                return $null
            }
            $target = [IO.Path]::GetFullPath($target, $linkParent)
        }
        $current = Resolve-FullPath -Path $target
    }
    return $null
}

function Resolve-CanonicalPath {
    param([Parameter(Mandatory = $true)][string]$Path)

    $full = Resolve-FullPath -Path $Path
    $suffix = [Collections.Generic.List[string]]::new()
    $cursor = $full

    while (-not [string]::IsNullOrEmpty($cursor)) {
        if (Test-EntryExistsNoFollow -Path $cursor) {
            $resolved = $null
            if ($IsWindows) {
                $nativeType = Ensure-MptStagingNativeType
                if ($null -ne $nativeType) {
                    $resolved = $nativeType::TryGetFinalPath($cursor)
                }
            }
            if ([string]::IsNullOrEmpty($resolved)) {
                $resolved = Resolve-LinkTargetFallback -Path $cursor
            }
            if ([string]::IsNullOrEmpty($resolved)) {
                $resolved = $cursor
            }
            for ($i = $suffix.Count - 1; $i -ge 0; $i--) {
                $resolved = Join-Path $resolved $suffix[$i]
            }
            return (Resolve-FullPath -Path $resolved)
        }
        if (Test-IsFilesystemRoot -Path $cursor) {
            break
        }
        $leaf = Split-Path -Leaf $cursor
        $parent = Split-Path -Parent $cursor
        if ([string]::IsNullOrEmpty($parent) -or (Test-PathEqual -Left $parent -Right $cursor)) {
            break
        }
        $suffix.Add($leaf)
        $cursor = $parent
    }

    return $full
}

function Assert-NoReparsePointInExistingPath {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Role,
        [switch]$CheckAllAncestors
    )

    $full = Resolve-FullPath -Path $Path
    $cursor = $full
    $foundExisting = $false

    while (-not [string]::IsNullOrEmpty($cursor)) {
        if (Test-IsFilesystemRoot -Path $cursor) {
            break
        }
        if (Test-EntryExistsNoFollow -Path $cursor) {
            if (Test-IsReparsePoint -Path $cursor) {
                throw "Refusing to traverse reparse point for $Role`: $cursor (from $full)"
            }
            if (-not $CheckAllAncestors -and $foundExisting) {
                break
            }
            $foundExisting = $true
        }
        $parent = Split-Path -Parent $cursor
        if ([string]::IsNullOrEmpty($parent) -or (Test-PathEqual -Left $parent -Right $cursor)) {
            break
        }
        $cursor = $parent
    }
}

function Get-TreeFilesNoReparse {
    param([Parameter(Mandatory = $true)][string]$RootPath)

    $rootFull = Resolve-FullPath -Path $RootPath
    if (Test-IsReparsePoint -Path $rootFull) {
        throw "Refusing to traverse reparse point directory: $rootFull"
    }
    $rootPrefix = $rootFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $files = [Collections.Generic.List[IO.FileInfo]]::new()
    $stack = [Collections.Generic.Stack[string]]::new()
    $stack.Push($rootFull)

    while ($stack.Count -gt 0) {
        $dirPath = $stack.Pop()
        $dirInfo = [IO.DirectoryInfo]::new($dirPath)
        foreach ($entry in $dirInfo.EnumerateFileSystemInfos()) {
            if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Refusing to traverse reparse point inside staging tree: $($entry.FullName)"
            }
            if (-not $entry.FullName.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing entry escaping staging tree root ($rootFull): $($entry.FullName)"
            }
            if (($entry.Attributes -band [IO.FileAttributes]::Directory) -ne 0) {
                $stack.Push($entry.FullName)
            }
            elseif ($entry -is [IO.FileInfo]) {
                $files.Add($entry)
            }
        }
    }
    return $files.ToArray()
}

function Test-PeHasClrHeader {
    <#
      Inspects PE32 / PE32+ headers for a non-zero COM Descriptor (CLR Runtime)
      data directory (index 14). Returns $true if the binary is a managed .NET PE.
    #>
    param([Parameter(Mandatory = $true)][string]$FilePath)

    $stream = [IO.File]::OpenRead($FilePath)
    try {
        if ($stream.Length -lt 0x40) {
            return $false
        }
        $reader = [IO.BinaryReader]::new($stream)
        $mz = $reader.ReadUInt16()
        if ($mz -ne 0x5A4D) {
            return $false
        }
        $stream.Position = 0x3C
        $peOffset = $reader.ReadInt32()
        if ($peOffset -lt 0 -or ($peOffset + 24) -gt $stream.Length) {
            return $false
        }
        $stream.Position = $peOffset
        $peSig = $reader.ReadUInt32()
        if ($peSig -ne 0x00004550) {
            return $false
        }
        # Skip COFF header (20 bytes) to reach optional header.
        $optionalOffset = $peOffset + 24
        if (($optionalOffset + 2) -gt $stream.Length) {
            return $false
        }
        $stream.Position = $optionalOffset
        $magic = $reader.ReadUInt16()
        # DataDirectory[14] (COM descriptor): PE32 = +96 + 14*8, PE32+ = +112 + 14*8
        $comDirOffset = switch ($magic) {
            0x010B { $optionalOffset + 96 + (14 * 8) }
            0x020B { $optionalOffset + 112 + (14 * 8) }
            default { return $false }
        }
        if (($comDirOffset + 8) -gt $stream.Length) {
            return $false
        }
        $stream.Position = $comDirOffset
        $comRva = $reader.ReadUInt32()
        $comSize = $reader.ReadUInt32()
        return ($comRva -ne 0 -or $comSize -ne 0)
    }
    finally {
        $stream.Dispose()
    }
}

function Assert-NoDotNetArtifacts {
    param([Parameter(Mandatory = $true)][string]$RootPath)

    $rootFull = Resolve-FullPath -Path $RootPath
    $files = @(Get-TreeFilesNoReparse -RootPath $rootFull)
    foreach ($relDir in $forbiddenDirs) {
        $relSafe = $relDir.Replace('/', [IO.Path]::DirectorySeparatorChar).Replace('\', [IO.Path]::DirectorySeparatorChar)
        $candidate = Resolve-FullPath -Path (Join-Path $rootFull $relSafe)
        if (-not (Test-PathStrictlyInside -Parent $rootFull -Child $candidate)) {
            throw "Forbidden directory pattern escapes root: $relDir"
        }
        if (Test-EntryExistsNoFollow -Path $candidate) {
            throw "Forbidden .NET directory detected in staging input/output: $relDir ($candidate)"
        }
    }

    foreach ($file in $files) {
        $name = $file.Name
        foreach ($pattern in $forbiddenPatterns) {
            if ($name -like $pattern) {
                throw "Forbidden .NET artifact detected ($pattern): $($file.FullName)"
            }
        }
        if ($file.Extension.Equals('.exe', [StringComparison]::OrdinalIgnoreCase) -or
            $file.Extension.Equals('.dll', [StringComparison]::OrdinalIgnoreCase)) {
            if (Test-PeHasClrHeader -FilePath $file.FullName) {
                throw "Managed .NET PE executable/assembly rejected (CLR header present): $($file.FullName)"
            }
        }
    }
}

function Assert-NoPrivateKeyFile {
    param([Parameter(Mandatory = $true)][string]$Path)

    $name = [IO.Path]::GetFileName($Path).ToLowerInvariant()
    if ($name -like '*private*' -or $name -like '*.key' -or $name -like '*.pem' -or $name -like '*.pfx') {
        throw "Refusing to stage suspected private key material: $Path"
    }
    $content = ([IO.File]::ReadAllText($Path, [Text.UTF8Encoding]::new($false))).Trim().TrimStart([char]0xFEFF)
    if ($content -notmatch '^[0-9a-fA-F]{64}$') {
        throw "Public key file must contain exactly 64 hex characters (raw 32-byte Ed25519 public key): $Path"
    }
    return $content.ToLowerInvariant()
}

function Write-Utf8NoBomNew {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )

    $parent = Split-Path -Parent $Path
    if (-not [string]::IsNullOrWhiteSpace($parent) -and -not [IO.Directory]::Exists($parent)) {
        New-Item -ItemType Directory -Path $parent -ErrorAction Stop | Out-Null
    }
    $bytes = [Text.UTF8Encoding]::new($false).GetBytes($Content)
    $stream = [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    $completed = $false
    try {
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Flush()
        $completed = $true
    }
    finally {
        $stream.Dispose()
        if (-not $completed) {
            try { [IO.File]::Delete($Path) } catch { }
        }
    }
}

function Copy-FileNoOverwrite {
    param(
        [Parameter(Mandatory = $true)][string]$SourcePath,
        [Parameter(Mandatory = $true)][string]$DestinationPath
    )

    if (Test-IsReparsePoint -Path $SourcePath) {
        throw "Refusing to copy reparse point file: $SourcePath"
    }
    $inStream = [IO.File]::Open($SourcePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $outStream = [IO.File]::Open($DestinationPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $completed = $false
        try {
            $inStream.CopyTo($outStream)
            $outStream.Flush()
            $completed = $true
        }
        finally {
            $outStream.Dispose()
            if (-not $completed) {
                try { [IO.File]::Delete($DestinationPath) } catch { }
            }
        }
    }
    finally {
        $inStream.Dispose()
    }
}

function Copy-FileBoundedNoOverwrite {
    param(
        [Parameter(Mandatory = $true)][string]$SourcePath,
        [Parameter(Mandatory = $true)][string]$DestinationPath,
        [Parameter(Mandatory = $true)][int64]$MaxBytes
    )

    if ($MaxBytes -lt 0L) {
        throw "MaxBytes must be non-negative: $MaxBytes"
    }
    $blockedAttrs = (
        [IO.FileAttributes]::ReparsePoint -bor
        [IO.FileAttributes]::Directory -bor
        [IO.FileAttributes]::Device -bor
        [IO.FileAttributes]::Offline
    )
    $srcAttrs = [IO.File]::GetAttributes($SourcePath)
    if (($srcAttrs -band $blockedAttrs) -ne 0) {
        throw "Refusing to copy non-regular or reparse point file ($srcAttrs): $SourcePath"
    }
    $inStream = [IO.File]::Open($SourcePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $postOpenAttrs = [IO.File]::GetAttributes($SourcePath)
        if (($postOpenAttrs -band $blockedAttrs) -ne 0) {
            throw "Refusing to copy non-regular or reparse point file ($postOpenAttrs): $SourcePath"
        }
        if ($inStream.Length -gt $MaxBytes) {
            throw "File exceeds maximum allowed size of $MaxBytes bytes ($($inStream.Length) bytes): $SourcePath"
        }
        $outStream = [IO.File]::Open($DestinationPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $completed = $false
        try {
            $buffer = [byte[]]::new(65536)
            [int64]$total = 0L
            while ($true) {
                $read = $inStream.Read($buffer, 0, $buffer.Length)
                if ($read -le 0) {
                    break
                }
                if ($read -gt ($MaxBytes - $total)) {
                    throw "File grew past maximum allowed size of $MaxBytes bytes while copying: $SourcePath"
                }
                $outStream.Write($buffer, 0, $read)
                $total += [int64]$read
            }
            $outStream.Flush()
            $completed = $true
        }
        finally {
            $outStream.Dispose()
            if (-not $completed) {
                try { [IO.File]::Delete($DestinationPath) } catch { }
            }
        }
    }
    finally {
        $inStream.Dispose()
    }
}

function Assert-MaintenanceEnvelope {
    <#
      Self-contained structural validator for the MPTMNT01 maintenance package envelope.
      Wire layout (header = 116 bytes, payload starts at offset 116):
        [0..8)    ASCII magic 'MPTMNT01'
        [8..16)   LE u64 sequence/generation (must be > 0)
        [16..20)  LE u32 payload length (must be > 0, total <= MaxBytes <= 32 MiB)
        [20..52)  32-byte SHA-256 of payload / mpt-maintenance.exe
        [52..116) 64-byte non-zero signature (cryptographic verification is done separately)
        [116..)   exact mpt-maintenance.exe bytes
    #>
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$PackagePath,
        [Parameter(Mandatory = $true)][string]$ExecutablePath,
        [int64]$MaxBytes = 33554432L
    )

    $hardMaxBytes = 33554432L
    $headerSize = 116
    if ($MaxBytes -lt [int64]$headerSize -or $MaxBytes -gt $hardMaxBytes) {
        throw "MaxBytes must be between $headerSize and $hardMaxBytes (32 MiB): $MaxBytes"
    }

    $blockedAttrs = (
        [IO.FileAttributes]::ReparsePoint -bor
        [IO.FileAttributes]::Directory -bor
        [IO.FileAttributes]::Device -bor
        [IO.FileAttributes]::Offline
    )
    $reservedNames = @(
        'CON', 'PRN', 'AUX', 'NUL',
        'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9',
        'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9'
    )

    $inputs = @(
        @{ Label = 'Maintenance package'; Raw = $PackagePath }
        @{ Label = 'Maintenance executable'; Raw = $ExecutablePath }
    )
    $resolved = @{}
    foreach ($entry in $inputs) {
        $label = [string]$entry.Label
        $rawPath = [string]$entry.Raw
        if ([string]::IsNullOrWhiteSpace($rawPath)) {
            throw "${label} path must not be empty or whitespace."
        }
        if ($rawPath.IndexOf([char]0) -ge 0) {
            throw "${label} path must not contain NUL characters."
        }
        foreach ($ch in $rawPath.ToCharArray()) {
            if ([int]$ch -lt 0x20) {
                throw "${label} path must not contain control characters."
            }
        }
        if ($rawPath.EndsWith('\') -or $rawPath.EndsWith('/')) {
            throw "Refusing trailing path separator for ${label}: $rawPath"
        }

        $candidate = $rawPath
        $slashNorm = $candidate.Replace('/', '\')
        if ($slashNorm.StartsWith('\\.\', [StringComparison]::Ordinal)) {
            throw "Refusing device namespace path for ${label}: $rawPath"
        }
        if ($slashNorm.StartsWith('\\?\UNC\', [StringComparison]::OrdinalIgnoreCase)) {
            $candidate = '\\' + $slashNorm.Substring(8)
        }
        elseif ($slashNorm.StartsWith('\\?\', [StringComparison]::Ordinal)) {
            $rest = $slashNorm.Substring(4)
            if ($rest -notmatch '^[A-Za-z]:[\\/]') {
                throw "Refusing unsupported extended-length device path for ${label}: $rawPath"
            }
            $candidate = $rest
        }
        elseif ($IsWindows -and $candidate -match '^[A-Za-z]:(?![\\/])') {
            throw "Refusing drive-relative path for ${label}: $rawPath"
        }

        if ($IsWindows) {
            if ($candidate.StartsWith('\\', [StringComparison]::Ordinal) -or
                $candidate.Replace('/', '\').StartsWith('\\', [StringComparison]::Ordinal)) {
                throw "Refusing non-local UNC path for ${label}: $rawPath"
            }
            $colonCheck = $candidate
            if ($candidate.Length -ge 2 -and $candidate[0] -match '[A-Za-z]' -and $candidate[1] -eq ':') {
                $colonCheck = $candidate.Substring(2)
            }
            if ($colonCheck.Contains(':')) {
                throw "Refusing path containing unexpected colon (alternate data stream) for ${label}: $rawPath"
            }
            foreach ($seg in ($candidate -split '[\\/]')) {
                if ([string]::IsNullOrEmpty($seg) -or $seg -eq '.' -or $seg -eq '..') {
                    continue
                }
                if ($seg.Length -eq 2 -and $seg[0] -match '[A-Za-z]' -and $seg[1] -eq ':') {
                    continue
                }
                if ($seg.EndsWith('.') -or $seg.EndsWith(' ')) {
                    throw "Refusing path with trailing dot or space segment for ${label}: $rawPath"
                }
            }
        }

        if ([IO.Path]::IsPathFullyQualified($candidate)) {
            $fullPath = [IO.Path]::GetFullPath($candidate)
        }
        else {
            $baseDir = (Get-Location -PSProvider FileSystem).ProviderPath
            $fullPath = [IO.Path]::GetFullPath($candidate, $baseDir)
        }
        $rootWithSep = [IO.Path]::GetPathRoot($fullPath)
        $rootTrim = $rootWithSep.TrimEnd('\', '/')
        if ($fullPath.TrimEnd('\', '/').Equals($rootTrim, [StringComparison]::OrdinalIgnoreCase)) {
            throw "Refusing filesystem root path for ${label}: $fullPath"
        }

        $leaf = [IO.Path]::GetFileName($fullPath)
        if ([string]::IsNullOrWhiteSpace($leaf) -or $leaf -eq '.' -or $leaf -eq '..') {
            throw "Refusing invalid filename for ${label}: $fullPath"
        }
        if ($IsWindows) {
            if ($fullPath.StartsWith('\\', [StringComparison]::Ordinal)) {
                throw "Refusing non-local UNC path for ${label}: $fullPath"
            }
            if ($leaf.IndexOfAny([char[]]@('<', '>', '"', '|', '?', '*')) -ge 0) {
                throw "Refusing invalid filename characters for ${label}: $fullPath"
            }
            $stem = ($leaf -split '\.', 2)[0]
            foreach ($reserved in $reservedNames) {
                if ($stem.Equals($reserved, [StringComparison]::OrdinalIgnoreCase)) {
                    throw "Refusing reserved Windows device name for ${label}: $fullPath"
                }
            }
            if ($rootWithSep -match '^[A-Za-z]:\\?$') {
                $driveInfo = [IO.DriveInfo]::new($rootWithSep)
                if ($driveInfo.DriveType -eq [IO.DriveType]::Network -or
                    $driveInfo.DriveType -eq [IO.DriveType]::NoRootDirectory -or
                    $driveInfo.DriveType -eq [IO.DriveType]::Unknown) {
                    throw "Refusing non-local drive ($($driveInfo.DriveType)) for ${label}: $fullPath"
                }
            }
        }

        $cursor = $fullPath
        $foundExisting = $false
        while (-not [string]::IsNullOrEmpty($cursor)) {
            if ($cursor.TrimEnd('\', '/').Equals($rootTrim, [StringComparison]::OrdinalIgnoreCase)) {
                break
            }
            $entryAttrs = $null
            $entryExists = $false
            try {
                $entryAttrs = [IO.File]::GetAttributes($cursor)
                $entryExists = $true
            }
            catch [IO.FileNotFoundException] { }
            catch [IO.DirectoryNotFoundException] { }
            if ($entryExists) {
                if (($entryAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    throw "Refusing reparse point for ${label}: $cursor (from $fullPath)"
                }
                if (-not $IsWindows -and $foundExisting) {
                    break
                }
                $foundExisting = $true
            }
            $parent = [IO.Path]::GetDirectoryName($cursor)
            if ([string]::IsNullOrEmpty($parent) -or $parent.Equals($cursor, [StringComparison]::OrdinalIgnoreCase)) {
                break
            }
            $cursor = $parent
        }

        $fileAttrs = $null
        try {
            $fileAttrs = [IO.File]::GetAttributes($fullPath)
        }
        catch [IO.FileNotFoundException] {
            throw "${label} file does not exist: $fullPath"
        }
        catch [IO.DirectoryNotFoundException] {
            throw "${label} file does not exist: $fullPath"
        }
        if (($fileAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing reparse point for ${label}: $fullPath"
        }
        if (($fileAttrs -band $blockedAttrs) -ne 0) {
            throw "Refusing non-regular file ($fileAttrs) for ${label}: $fullPath"
        }
        if (-not [IO.File]::Exists($fullPath)) {
            throw "${label} path is not a regular file: $fullPath"
        }

        $resolved[$label] = $fullPath
    }

    $pkgFull = [string]$resolved['Maintenance package']
    $exeFull = [string]$resolved['Maintenance executable']

    $pkgStream = [IO.File]::Open($pkgFull, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $postPkgAttrs = [IO.File]::GetAttributes($pkgFull)
        if (($postPkgAttrs -band $blockedAttrs) -ne 0) {
            throw "Refusing non-regular or reparse point file ($postPkgAttrs) for Maintenance package: $pkgFull"
        }
        $exeStream = [IO.File]::Open($exeFull, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        try {
            $postExeAttrs = [IO.File]::GetAttributes($exeFull)
            if (($postExeAttrs -band $blockedAttrs) -ne 0) {
                throw "Refusing non-regular or reparse point file ($postExeAttrs) for Maintenance executable: $exeFull"
            }

            [int64]$pkgLength = $pkgStream.Length
            if ($pkgLength -lt [int64]$headerSize) {
                throw "Maintenance package is too small ($pkgLength bytes; minimum header is $headerSize bytes): $pkgFull"
            }
            if ($pkgLength -gt $MaxBytes) {
                throw "Maintenance package exceeds maximum allowed size of $MaxBytes bytes ($pkgLength bytes): $pkgFull"
            }

            $header = [byte[]]::new($headerSize)
            $headerRead = 0
            while ($headerRead -lt $headerSize) {
                $n = $pkgStream.Read($header, $headerRead, $headerSize - $headerRead)
                if ($n -le 0) {
                    throw "Maintenance package header is truncated (read $headerRead of $headerSize bytes): $pkgFull"
                }
                $headerRead += $n
            }

            [byte[]]$expectedMagic = [byte[]](0x4D, 0x50, 0x54, 0x4D, 0x4E, 0x54, 0x30, 0x31)
            for ($i = 0; $i -lt 8; $i++) {
                if ($header[$i] -ne $expectedMagic[$i]) {
                    throw "Maintenance package has invalid wire magic (expected 8-byte ASCII 'MPTMNT01'): $pkgFull"
                }
            }

            $seqBytes = [byte[]]::new(8)
            [Array]::Copy($header, 8, $seqBytes, 0, 8)
            $lenBytes = [byte[]]::new(4)
            [Array]::Copy($header, 16, $lenBytes, 0, 4)
            if (-not [BitConverter]::IsLittleEndian) {
                [Array]::Reverse($seqBytes)
                [Array]::Reverse($lenBytes)
            }
            [uint64]$sequence = [BitConverter]::ToUInt64($seqBytes, 0)
            if ($sequence -eq ([uint64]0)) {
                throw "Maintenance package sequence/generation field must be positive (> 0): $pkgFull"
            }
            [uint32]$payloadLength = [BitConverter]::ToUInt32($lenBytes, 0)
            if ($payloadLength -eq ([uint32]0)) {
                throw "Maintenance package payload length must be positive (> 0): $pkgFull"
            }
            [int64]$payloadLength64 = [int64]$payloadLength
            [int64]$expectedTotalLength = [int64]$headerSize + $payloadLength64
            if ($expectedTotalLength -gt $MaxBytes) {
                throw "Maintenance package payload length ($payloadLength64 bytes) exceeds maximum envelope size ($MaxBytes bytes): $pkgFull"
            }
            if ($pkgLength -ne $expectedTotalLength) {
                throw "Maintenance package length mismatch: file is $pkgLength bytes, expected $expectedTotalLength bytes ($headerSize-byte header + $payloadLength64-byte payload)."
            }
            if ($exeStream.Length -ne $payloadLength64) {
                throw "Maintenance executable length ($($exeStream.Length) bytes) does not match envelope payload length ($payloadLength64 bytes)."
            }

            $signatureNonZero = $false
            for ($i = 52; $i -lt 116; $i++) {
                if ($header[$i] -ne 0) {
                    $signatureNonZero = $true
                    break
                }
            }
            if (-not $signatureNonZero) {
                throw "Maintenance package signature field must be non-zero (64 bytes): $pkgFull"
            }

            $payloadSha = [Security.Cryptography.IncrementalHash]::CreateHash([Security.Cryptography.HashAlgorithmName]::SHA256)
            try {
                $pkgBuf = [byte[]]::new(65536)
                $exeBuf = [byte[]]::new(65536)
                [int64]$totalPayloadRead = 0L
                while ($true) {
                    $pRead = $pkgStream.Read($pkgBuf, 0, $pkgBuf.Length)
                    if ($pRead -le 0) {
                        break
                    }
                    if ($pRead -gt ($payloadLength64 - $totalPayloadRead)) {
                        throw "Maintenance package payload grew past declared length ($payloadLength64 bytes) while reading: $pkgFull"
                    }
                    $eGot = 0
                    while ($eGot -lt $pRead) {
                        $eRead = $exeStream.Read($exeBuf, $eGot, $pRead - $eGot)
                        if ($eRead -le 0) {
                            throw "Maintenance executable ended early at offset $($totalPayloadRead + [int64]$eGot) (expected $payloadLength64 bytes): $exeFull"
                        }
                        $eGot += $eRead
                    }
                    $pkgChunkB64 = [Convert]::ToBase64String($pkgBuf, 0, $pRead)
                    $exeChunkB64 = [Convert]::ToBase64String($exeBuf, 0, $pRead)
                    if (-not [string]::Equals($pkgChunkB64, $exeChunkB64, [StringComparison]::Ordinal)) {
                        throw "Maintenance package payload bytes do not match maintenance executable near offset $totalPayloadRead."
                    }
                    $payloadSha.AppendData($pkgBuf, 0, $pRead)
                    $totalPayloadRead += [int64]$pRead
                }
                if ($totalPayloadRead -ne $payloadLength64) {
                    throw "Maintenance package payload ended early at $totalPayloadRead bytes (expected $payloadLength64 bytes): $pkgFull"
                }
                if ($exeStream.Read($exeBuf, 0, 1) -gt 0) {
                    throw "Maintenance executable grew past declared payload length ($payloadLength64 bytes) while reading: $exeFull"
                }

                $computedHash = $payloadSha.GetHashAndReset()
                if ($computedHash.Length -ne 32) {
                    throw "Unexpected SHA-256 digest length: $($computedHash.Length)"
                }
                for ($i = 0; $i -lt 32; $i++) {
                    if ($computedHash[$i] -ne $header[20 + $i]) {
                        throw "Maintenance package header SHA-256 does not match payload and maintenance executable bytes."
                    }
                }
                $computedShaHex = [BitConverter]::ToString($computedHash).Replace('-', '').ToLowerInvariant()

                return [pscustomobject]@{
                    magic = 'MPTMNT01'
                    sequence = $sequence
                    payloadOffset = $headerSize
                    payloadLength = $payloadLength64
                    payloadSha256 = $computedShaHex
                    packageLength = $pkgLength
                }
            }
            finally {
                $payloadSha.Dispose()
            }
        }
        finally {
            $exeStream.Dispose()
        }
    }
    finally {
        $pkgStream.Dispose()
    }
}

function Write-ZipFromDirectoryNoReparse {
    param(
        [Parameter(Mandatory = $true)][string]$SourceDir,
        [Parameter(Mandatory = $true)][string]$ZipPath
    )

    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem

    $sourceFull = Resolve-FullPath -Path $SourceDir
    $sourcePrefix = $sourceFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $files = @(Get-TreeFilesNoReparse -RootPath $sourceFull |
        Sort-Object { $_.FullName.ToLowerInvariant() })

    $zipStream = [IO.File]::Open($ZipPath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    $completed = $false
    try {
        $archive = [IO.Compression.ZipArchive]::new($zipStream, [IO.Compression.ZipArchiveMode]::Create, $true)
        try {
            foreach ($file in $files) {
                $rel = $file.FullName.Substring($sourcePrefix.Length).Replace('\', '/')
                $entry = $archive.CreateEntry($rel, [IO.Compression.CompressionLevel]::Optimal)
                $entryStream = $entry.Open()
                try {
                    $inStream = [IO.File]::Open($file.FullName, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
                    try {
                        $inStream.CopyTo($entryStream)
                    }
                    finally {
                        $inStream.Dispose()
                    }
                }
                finally {
                    $entryStream.Dispose()
                }
            }
        }
        finally {
            $archive.Dispose()
        }
        $zipStream.Flush()
        $completed = $true
    }
    finally {
        $zipStream.Dispose()
        if (-not $completed) {
            try { [IO.File]::Delete($ZipPath) } catch { }
        }
    }
}

function Remove-OwnedStageTempDir {
    param(
        [Parameter(Mandatory = $true)][string]$StageDir,
        [Parameter(Mandatory = $true)][string]$ExpectedParent
    )

    $stageFull = Resolve-FullPath -Path $StageDir
    $parentFull = Resolve-FullPath -Path $ExpectedParent
    $actualParent = Split-Path -Parent $stageFull
    $leaf = Split-Path -Leaf $stageFull
    if ([string]::IsNullOrEmpty($actualParent) -or
        -not (Test-PathEqual -Left $actualParent -Right $parentFull) -or
        $leaf -notmatch '^\.mpt-stage-[0-9a-f]{32}$') {
        throw "Refusing to remove unowned staging directory: $stageFull"
    }
    if (-not (Test-EntryExistsNoFollow -Path $stageFull)) {
        return
    }
    if (Test-IsReparsePoint -Path $stageFull) {
        throw "Refusing to remove reparse point staging directory: $stageFull"
    }
    if (-not [IO.Directory]::Exists($stageFull)) {
        throw "Refusing to remove non-directory staging path: $stageFull"
    }

    $rootPrefix = $stageFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    $filesToDelete = [Collections.Generic.List[string]]::new()
    $dirsPostOrder = [Collections.Generic.List[string]]::new()
    $stack = [Collections.Generic.Stack[string]]::new()
    $stack.Push($stageFull)

    while ($stack.Count -gt 0) {
        $dirPath = $stack.Pop()
        $dirsPostOrder.Add($dirPath)
        $dirInfo = [IO.DirectoryInfo]::new($dirPath)
        foreach ($entry in $dirInfo.EnumerateFileSystemInfos()) {
            if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                throw "Refusing to traverse/delete reparse point inside staging directory: $($entry.FullName)"
            }
            if (-not $entry.FullName.StartsWith($rootPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Refusing to delete entry outside staging directory ($stageFull): $($entry.FullName)"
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
        try {
            $attrs = [IO.File]::GetAttributes($filePath)
            if (($attrs -band [IO.FileAttributes]::ReadOnly) -ne 0) {
                [IO.File]::SetAttributes($filePath, ($attrs -band (-bnot [IO.FileAttributes]::ReadOnly)))
            }
        }
        catch { }
        [IO.File]::Delete($filePath)
    }
    for ($i = $dirsPostOrder.Count - 1; $i -ge 0; $i--) {
        [IO.Directory]::Delete($dirsPostOrder[$i], $false)
    }
}

function Get-Sha256Lower {
    param([Parameter(Mandatory = $true)][string]$Path)

    return (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

foreach ($exe in $requiredExecutables) {
    Assert-SafeSingleFileName -Name $exe -Role 'required executable'
}
foreach ($exe in $optionalExecutables) {
    Assert-SafeSingleFileName -Name $exe -Role 'optional executable'
}
$manifestAssetName = [string]$spec.feedAssets.fullManifest
$zipAssetName = [string]$spec.feedAssets.fullZip
$feedAssetName = "channel-$Channel.json"
$maintenanceExeName = 'mpt-maintenance.exe'
$maintenanceAssetName = 'mpt-maintenance.pkg'
Assert-SafeSingleFileName -Name $manifestAssetName -Role 'manifest asset'
Assert-SafeSingleFileName -Name $zipAssetName -Role 'zip asset'
Assert-SafeSingleFileName -Name $feedAssetName -Role 'channel feed asset'
Assert-SafeSingleFileName -Name $maintenanceAssetName -Role 'maintenance package asset'
$reservedRootNames = @($requiredExecutables) + @($optionalExecutables) + @(
    $manifestAssetName, $zipAssetName, $feedAssetName,
    'build-provenance.json', 'ota-signing-public-key.txt', 'assets'
)
foreach ($reservedRootName in $reservedRootNames) {
    if ($maintenanceAssetName.Equals($reservedRootName, [StringComparison]::OrdinalIgnoreCase)) {
        throw "Maintenance package asset name '$maintenanceAssetName' collides with reserved layout entry '$reservedRootName'."
    }
}

$scriptDirCanonical = Resolve-CanonicalPath -Path $PSScriptRoot
$specCanonical = Resolve-CanonicalPath -Path $specPath

$binaryDirFull = Resolve-FullPath -Path $BinaryDir
$outputDirFull = Resolve-FullPath -Path $OutputDir
$binaryDirCanonical = Resolve-CanonicalPath -Path $binaryDirFull
$outputDirCanonical = Resolve-CanonicalPath -Path $outputDirFull

if ((Test-IsFilesystemRoot -Path $binaryDirFull) -or (Test-IsFilesystemRoot -Path $binaryDirCanonical)) {
    throw "Refusing to use filesystem root as BinaryDir: $binaryDirFull"
}
if ((Test-IsFilesystemRoot -Path $outputDirFull) -or (Test-IsFilesystemRoot -Path $outputDirCanonical)) {
    throw "Refusing to use filesystem root as OutputDir: $outputDirFull"
}
if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $binaryDirCanonical) {
    throw "OutputDir must not overlap BinaryDir: OutputDir='$outputDirFull' BinaryDir='$binaryDirFull'"
}
if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $scriptDirCanonical) {
    throw "OutputDir must not overlap packaging script directory: OutputDir='$outputDirFull' ScriptDir='$PSScriptRoot'"
}
if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $specCanonical) {
    throw "OutputDir must not overlap layout spec file: OutputDir='$outputDirFull' Spec='$specPath'"
}

$assetsFull = ''
$assetsCanonical = ''
if (-not [string]::IsNullOrWhiteSpace($AssetsDir)) {
    $assetsFull = Resolve-FullPath -Path $AssetsDir
    $assetsCanonical = Resolve-CanonicalPath -Path $assetsFull
    if ((Test-IsFilesystemRoot -Path $assetsFull) -or (Test-IsFilesystemRoot -Path $assetsCanonical)) {
        throw "Refusing to use filesystem root as AssetsDir: $assetsFull"
    }
    if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $assetsCanonical) {
        throw "OutputDir must not overlap AssetsDir: OutputDir='$outputDirFull' AssetsDir='$assetsFull'"
    }
}

$publicKeyFull = ''
$publicKeyCanonical = ''
if (-not [string]::IsNullOrWhiteSpace($PublicKeyFile)) {
    $publicKeyFull = Resolve-FullPath -Path $PublicKeyFile
    $publicKeyCanonical = Resolve-CanonicalPath -Path $publicKeyFull
    if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $publicKeyCanonical) {
        throw "OutputDir must not overlap PublicKeyFile: OutputDir='$outputDirFull' PublicKeyFile='$publicKeyFull'"
    }
}

$hasMaintenancePackage = $false
$maintenancePackageFull = ''
$maintenancePackageCanonical = ''
$maintenanceMaxBytes = 33554432L
if ($PSBoundParameters.ContainsKey('MaintenancePackage') -and -not [string]::IsNullOrEmpty($MaintenancePackage)) {
    if ([string]::IsNullOrWhiteSpace($MaintenancePackage)) {
        throw "MaintenancePackage path must not be whitespace."
    }
    if ($MaintenancePackage.EndsWith('\') -or $MaintenancePackage.EndsWith('/')) {
        throw "Refusing trailing path separator for MaintenancePackage file: $MaintenancePackage"
    }
    $hasMaintenancePackage = $true
    $maintenancePackageFull = Resolve-FullPath -Path $MaintenancePackage
    $maintenancePackageLeaf = [IO.Path]::GetFileName($maintenancePackageFull)
    Assert-SafeSingleFileName -Name $maintenancePackageLeaf -Role 'MaintenancePackage'
    Assert-NoReparsePointInExistingPath -Path $maintenancePackageFull -Role 'MaintenancePackage' -CheckAllAncestors:([bool]$IsWindows)
    $maintenancePackageCanonical = Resolve-CanonicalPath -Path $maintenancePackageFull
    if ($IsWindows) {
        if ($maintenancePackageFull.StartsWith('\\', [StringComparison]::Ordinal) -or
            $maintenancePackageCanonical.StartsWith('\\', [StringComparison]::Ordinal)) {
            throw "Refusing non-local UNC path for MaintenancePackage: $MaintenancePackage"
        }
        $maintenanceDriveRoot = [IO.Path]::GetPathRoot($maintenancePackageCanonical)
        if (-not [string]::IsNullOrEmpty($maintenanceDriveRoot) -and $maintenanceDriveRoot -match '^[A-Za-z]:\\?$') {
            $maintenanceDriveInfo = [IO.DriveInfo]::new($maintenanceDriveRoot)
            if ($maintenanceDriveInfo.DriveType -eq [IO.DriveType]::Network -or
                $maintenanceDriveInfo.DriveType -eq [IO.DriveType]::NoRootDirectory -or
                $maintenanceDriveInfo.DriveType -eq [IO.DriveType]::Unknown) {
                throw "Refusing non-local drive ($($maintenanceDriveInfo.DriveType)) for MaintenancePackage: $MaintenancePackage"
            }
        }
    }
    if ((Test-IsFilesystemRoot -Path $maintenancePackageFull) -or (Test-IsFilesystemRoot -Path $maintenancePackageCanonical)) {
        throw "Refusing to use filesystem root as MaintenancePackage: $maintenancePackageFull"
    }
    if (Test-PathsOverlap -PathA $outputDirCanonical -PathB $maintenancePackageCanonical) {
        throw "OutputDir must not overlap MaintenancePackage: OutputDir='$outputDirFull' MaintenancePackage='$maintenancePackageFull'"
    }
    if (Test-PathsOverlap -PathA $scriptDirCanonical -PathB $maintenancePackageCanonical) {
        throw "MaintenancePackage must not overlap packaging script directory: MaintenancePackage='$maintenancePackageFull' ScriptDir='$PSScriptRoot'"
    }
    if (Test-PathsOverlap -PathA $specCanonical -PathB $maintenancePackageCanonical) {
        throw "MaintenancePackage must not overlap layout spec file: MaintenancePackage='$maintenancePackageFull' Spec='$specPath'"
    }
    if (-not [string]::IsNullOrEmpty($publicKeyCanonical) -and (Test-PathsOverlap -PathA $publicKeyCanonical -PathB $maintenancePackageCanonical)) {
        throw "MaintenancePackage must not overlap PublicKeyFile: MaintenancePackage='$maintenancePackageFull' PublicKeyFile='$publicKeyFull'"
    }
}

$outputParent = Split-Path -Parent $outputDirFull
if ([string]::IsNullOrWhiteSpace($outputParent)) {
    throw "OutputDir must have a parent directory: $outputDirFull"
}

Assert-NoReparsePointInExistingPath -Path $binaryDirFull -Role 'BinaryDir' -CheckAllAncestors:([bool]$IsWindows)
Assert-NoReparsePointInExistingPath -Path $outputDirFull -Role 'OutputDir' -CheckAllAncestors:([bool]$IsWindows)
if (-not [string]::IsNullOrEmpty($assetsFull)) {
    Assert-NoReparsePointInExistingPath -Path $assetsFull -Role 'AssetsDir' -CheckAllAncestors:([bool]$IsWindows)
}
if (-not [string]::IsNullOrEmpty($publicKeyFull)) {
    Assert-NoReparsePointInExistingPath -Path $publicKeyFull -Role 'PublicKeyFile' -CheckAllAncestors:([bool]$IsWindows)
}

if (-not [IO.Directory]::Exists($binaryDirFull)) {
    throw "Compiled binary directory does not exist: $binaryDirFull"
}
if (-not [string]::IsNullOrEmpty($assetsFull) -and -not [IO.Directory]::Exists($assetsFull)) {
    throw "AssetsDir does not exist: $assetsFull"
}

$outputIsExistingEmptyDir = $false
if (Test-EntryExistsNoFollow -Path $outputDirFull) {
    if (Test-IsReparsePoint -Path $outputDirFull) {
        throw "Refusing to use reparse point as OutputDir: $outputDirFull"
    }
    if (-not [IO.Directory]::Exists($outputDirFull)) {
        throw "Refusing to overwrite existing non-directory OutputDir: $outputDirFull"
    }
    $hasEntries = $false
    foreach ($existingEntry in [IO.Directory]::EnumerateFileSystemEntries($outputDirFull)) {
        $hasEntries = $true
        break
    }
    if ($hasEntries) {
        throw "Refusing to overwrite existing non-empty or unowned OutputDir: $outputDirFull"
    }
    $outputIsExistingEmptyDir = $true
}

$plannedZipPath = ''
$plannedZipShaPath = ''
$plannedExternalManifestPath = ''
$plannedFeedPath = ''
if ($CreateZip) {
    $plannedZipPath = Join-Path $outputParent $zipAssetName
    $plannedZipShaPath = "$plannedZipPath.sha256"
    $plannedSiblingPaths = [Collections.Generic.List[string]]::new()
    $plannedSiblingPaths.Add($plannedZipPath)
    $plannedSiblingPaths.Add($plannedZipShaPath)
    if (-not $SkipManifest) {
        $plannedExternalManifestPath = Join-Path $outputParent $manifestAssetName
        $plannedSiblingPaths.Add($plannedExternalManifestPath)
    }
    if ($AllowUnsigned -and -not $SkipManifest) {
        $plannedFeedPath = Join-Path $outputParent $feedAssetName
        $plannedSiblingPaths.Add($plannedFeedPath)
    }

    $seenSiblingCanonicals = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    foreach ($siblingPath in $plannedSiblingPaths) {
        $siblingCanonical = Resolve-CanonicalPath -Path $siblingPath
        if (-not $seenSiblingCanonicals.Add($siblingCanonical)) {
            throw "Planned archive/sidecar path collides with another output artifact: $siblingPath"
        }
        if (Test-PathsOverlap -PathA $siblingCanonical -PathB $outputDirCanonical) {
            throw "Planned archive/sidecar path overlaps OutputDir: $siblingPath"
        }
        if (Test-PathsOverlap -PathA $siblingCanonical -PathB $binaryDirCanonical) {
            throw "Planned archive/sidecar path overlaps BinaryDir: $siblingPath"
        }
        if (-not [string]::IsNullOrEmpty($assetsCanonical) -and (Test-PathsOverlap -PathA $siblingCanonical -PathB $assetsCanonical)) {
            throw "Planned archive/sidecar path overlaps AssetsDir: $siblingPath"
        }
        if (-not [string]::IsNullOrEmpty($publicKeyCanonical) -and (Test-PathsOverlap -PathA $siblingCanonical -PathB $publicKeyCanonical)) {
            throw "Planned archive/sidecar path overlaps PublicKeyFile: $siblingPath"
        }
        if (-not [string]::IsNullOrEmpty($maintenancePackageCanonical) -and (Test-PathsOverlap -PathA $siblingCanonical -PathB $maintenancePackageCanonical)) {
            throw "Planned archive/sidecar path overlaps MaintenancePackage: $siblingPath"
        }
        if (Test-PathsOverlap -PathA $siblingCanonical -PathB $scriptDirCanonical) {
            throw "Planned archive/sidecar path overlaps packaging script directory: $siblingPath"
        }
        if (Test-PathsOverlap -PathA $siblingCanonical -PathB $specCanonical) {
            throw "Planned archive/sidecar path overlaps layout spec file: $siblingPath"
        }
        if (Test-EntryExistsNoFollow -Path $siblingPath) {
            throw "Refusing to overwrite existing release artifact: $siblingPath"
        }
    }
}

# Verify no forbidden .NET artifacts or reparse points exist in the input directory.
Assert-NoDotNetArtifacts -RootPath $binaryDirFull

# Verify every required root executable exists and is not a symlink or managed PE.
foreach ($exe in $requiredExecutables) {
    $srcExe = Join-Path $binaryDirFull $exe
    if (-not [IO.File]::Exists($srcExe)) {
        throw "Required Windows executable is missing from BinaryDir: $exe ($srcExe)"
    }
    if (Test-IsReparsePoint -Path $srcExe) {
        throw "Refusing to stage symlink executable: $srcExe"
    }
    if (Test-PeHasClrHeader -FilePath $srcExe) {
        throw "Required executable contains a .NET CLR header and is forbidden: $srcExe"
    }
}

# Include optional root executables (e.g., mpt-capture.exe) ONLY when present and valid.
$stagedOptionalExecutables = [Collections.Generic.List[string]]::new()
foreach ($exe in $optionalExecutables) {
    $srcExe = Join-Path $binaryDirFull $exe
    if (-not (Test-EntryExistsNoFollow -Path $srcExe)) {
        continue
    }
    if (Test-IsReparsePoint -Path $srcExe) {
        throw "Refusing to stage optional symlink executable: $srcExe"
    }
    if (-not [IO.File]::Exists($srcExe)) {
        throw "Optional executable path is not a regular file: $srcExe"
    }
    if (Test-PeHasClrHeader -FilePath $srcExe) {
        throw "Optional executable contains a .NET CLR header and is forbidden: $srcExe"
    }
    $stagedOptionalExecutables.Add($exe)
}

$publicKeyHex = ''
if (-not [string]::IsNullOrEmpty($publicKeyFull)) {
    if (Test-IsReparsePoint -Path $publicKeyFull) {
        throw "Refusing to read reparse point PublicKeyFile: $publicKeyFull"
    }
    if (-not [IO.File]::Exists($publicKeyFull)) {
        throw "Public key file does not exist: $publicKeyFull"
    }
    $publicKeyHex = Assert-NoPrivateKeyFile -Path $publicKeyFull
}

if (-not [string]::IsNullOrEmpty($assetsFull)) {
    $null = @(Get-TreeFilesNoReparse -RootPath $assetsFull)
}

$stagedMaintenanceExeName = ''
if ($hasMaintenancePackage) {
    foreach ($exe in (@($requiredExecutables) + @($stagedOptionalExecutables.ToArray()))) {
        if ($exe.Equals($maintenanceExeName, [StringComparison]::OrdinalIgnoreCase)) {
            $stagedMaintenanceExeName = $exe
            break
        }
    }
    if ([string]::IsNullOrEmpty($stagedMaintenanceExeName)) {
        throw "MaintenancePackage requires '$maintenanceExeName' to be staged simultaneously."
    }
    $preflightMaintenanceParams = @{
        PackagePath = $maintenancePackageFull
        ExecutablePath = Join-Path $binaryDirFull $stagedMaintenanceExeName
        MaxBytes = $maintenanceMaxBytes
    }
    $null = Assert-MaintenanceEnvelope @preflightMaintenanceParams
}

$plan = [ordered]@{
    binaryDir = $binaryDirFull
    outputDir = $outputDirFull
    version = $Version
    channel = $Channel
    runtime = 'rust-native'
    dotnetRequired = $false
    executables = $requiredExecutables
    optionalExecutablesStaged = $stagedOptionalExecutables.ToArray()
    maintenancePackageStaged = $hasMaintenancePackage
    maintenancePackageAsset = if ($hasMaintenancePackage) { $maintenanceAssetName } else { '' }
    createZip = $CreateZip.IsPresent
    skipManifest = $SkipManifest.IsPresent
    allowUnsignedFeed = $AllowUnsigned.IsPresent
    dryRun = $DryRun.IsPresent
}

if ($DryRun) {
    $plan | ConvertTo-Json -Depth 5
    return
}

if (-not [IO.Directory]::Exists($outputParent)) {
    New-Item -ItemType Directory -Path $outputParent -ErrorAction Stop | Out-Null
}
Assert-NoReparsePointInExistingPath -Path $outputParent -Role 'OutputDir parent' -CheckAllAncestors:([bool]$IsWindows)
$outputParentCanonical = Resolve-CanonicalPath -Path $outputParent

# Stage into a unique sibling temporary directory first, then move atomically into OutputDir
# without ever recursively deleting any caller-owned directory.
$stageTemp = ''
for ($attempt = 0; $attempt -lt 8; $attempt++) {
    $candidateTemp = Join-Path $outputParent (".mpt-stage-" + [Guid]::NewGuid().ToString('N'))
    if (-not (Test-EntryExistsNoFollow -Path $candidateTemp) -and -not (Test-PathEqual -Left $candidateTemp -Right $outputDirFull)) {
        $stageTemp = $candidateTemp
        break
    }
}
if ([string]::IsNullOrEmpty($stageTemp)) {
    throw "Could not allocate a unique temporary staging directory under: $outputParent"
}

$stageTempCreated = $false
$stageTempMoved = $false
$deletedEmptyOutputDir = $false
$createdSiblingFiles = [Collections.Generic.List[string]]::new()
$succeeded = $false

try {
    New-Item -ItemType Directory -Path $stageTemp -ErrorAction Stop | Out-Null
    $stageTempCreated = $true

    $exeEntries = [Collections.Generic.List[object]]::new()
    foreach ($exe in $requiredExecutables) {
        $srcExe = Join-Path $binaryDirFull $exe
        $dstExe = Join-Path $stageTemp $exe
        Copy-FileNoOverwrite -SourcePath $srcExe -DestinationPath $dstExe
        $item = Get-Item -LiteralPath $dstExe -Force
        $exeEntries.Add([ordered]@{
            name = $exe
            optional = $false
            length = [long]$item.Length
            sha256 = Get-Sha256Lower -Path $dstExe
        })
    }
    foreach ($exe in $stagedOptionalExecutables) {
        $srcExe = Join-Path $binaryDirFull $exe
        $dstExe = Join-Path $stageTemp $exe
        Copy-FileNoOverwrite -SourcePath $srcExe -DestinationPath $dstExe
        $item = Get-Item -LiteralPath $dstExe -Force
        $exeEntries.Add([ordered]@{
            name = $exe
            optional = $true
            length = [long]$item.Length
            sha256 = Get-Sha256Lower -Path $dstExe
        })
    }

    # Optional non-.NET static assets (e.g., icons). Debug symbols, foreign native libs, and reparse points excluded/rejected.
    if (-not [string]::IsNullOrEmpty($assetsFull)) {
        $dstAssets = Join-Path $stageTemp 'assets'
        $assetsPrefix = $assetsFull.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
        $blockedExts = @('.pdb', '.dbg', '.xml', '.so', '.dylib', '.a', '.dll', '.exe')
        foreach ($file in @(Get-TreeFilesNoReparse -RootPath $assetsFull)) {
            if ($blockedExts -contains $file.Extension.ToLowerInvariant()) {
                continue
            }
            if (-not $file.FullName.StartsWith($assetsPrefix, [StringComparison]::OrdinalIgnoreCase)) {
                throw "Asset path escaped AssetsDir ($assetsFull): $($file.FullName)"
            }
            $rel = $file.FullName.Substring($assetsPrefix.Length)
            $target = Resolve-FullPath -Path (Join-Path $dstAssets $rel)
            if (-not (Test-PathStrictlyInside -Parent $dstAssets -Child $target)) {
                throw "Asset target path escaped staged assets root ($dstAssets): $target"
            }
            $targetParent = Split-Path -Parent $target
            if (-not [IO.Directory]::Exists($targetParent)) {
                New-Item -ItemType Directory -Path $targetParent -ErrorAction Stop | Out-Null
            }
            Copy-FileNoOverwrite -SourcePath $file.FullName -DestinationPath $target
        }
    }

    if (-not [string]::IsNullOrEmpty($publicKeyHex)) {
        Write-Utf8NoBomNew -Path (Join-Path $stageTemp 'ota-signing-public-key.txt') -Content "$publicKeyHex`n"
    }

    $stagedMaintenanceInfo = $null
    $stagedMaintenancePkgSha = ''
    if ($hasMaintenancePackage) {
        $dstMaintenancePkg = Join-Path $stageTemp $maintenanceAssetName
        $dstMaintenanceExe = Join-Path $stageTemp $stagedMaintenanceExeName
        $copyMaintenanceParams = @{
            SourcePath = $maintenancePackageFull
            DestinationPath = $dstMaintenancePkg
            MaxBytes = $maintenanceMaxBytes
        }
        Copy-FileBoundedNoOverwrite @copyMaintenanceParams
        $stagedMaintenanceParams = @{
            PackagePath = $dstMaintenancePkg
            ExecutablePath = $dstMaintenanceExe
            MaxBytes = $maintenanceMaxBytes
        }
        $stagedMaintenanceInfo = Assert-MaintenanceEnvelope @stagedMaintenanceParams
        $stagedMaintenancePkgSha = Get-Sha256Lower -Path $dstMaintenancePkg
    }

    # Re-verify zero .NET artifacts and zero reparse points inside the staged layout.
    Assert-NoDotNetArtifacts -RootPath $stageTemp

    $provenance = [ordered]@{
        schemaVersion = 3
        product = 'MyPowerTools'
        version = $Version
        channel = $Channel
        platform = 'win-x64'
        runtime = 'rust-native'
        dotnetRequired = $false
        distributionMode = 'full'
        repository = $Repository
        generatedAtUtc = [DateTimeOffset]::UtcNow.ToString('O')
        layout = 'flat-root-executables'
        executables = $exeEntries.ToArray()
        optionalExecutablesStaged = $stagedOptionalExecutables.ToArray()
    }
    if ($hasMaintenancePackage) {
        $provenance['maintenancePackage'] = [ordered]@{
            name = $maintenanceAssetName
            length = [long]$stagedMaintenanceInfo.packageLength
            sha256 = $stagedMaintenancePkgSha
            format = $stagedMaintenanceInfo.magic
            sequence = $stagedMaintenanceInfo.sequence
            payloadExecutable = $stagedMaintenanceExeName
            payloadOffset = [int]$stagedMaintenanceInfo.payloadOffset
            payloadLength = [long]$stagedMaintenanceInfo.payloadLength
            payloadSha256 = $stagedMaintenanceInfo.payloadSha256
            signatureVerified = $false
        }
    }
    Write-Utf8NoBomNew -Path (Join-Path $stageTemp 'build-provenance.json') -Content ($provenance | ConvertTo-Json -Depth 6)

    $manifestPath = Join-Path $stageTemp $manifestAssetName
    $manifestSha256 = ''
    if (-not $SkipManifest) {
        $stagePrefix = $stageTemp.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
        $records = [Collections.Generic.List[object]]::new()
        foreach ($file in @(Get-TreeFilesNoReparse -RootPath $stageTemp |
            Sort-Object { $_.FullName.ToLowerInvariant() })) {
            if ($file.FullName.Equals($manifestPath, [StringComparison]::OrdinalIgnoreCase)) {
                continue
            }
            $rel = $file.FullName.Substring($stagePrefix.Length).Replace('\', '/')
            $records.Add([ordered]@{
                path = $rel
                length = [long]$file.Length
                sha256 = Get-Sha256Lower -Path $file.FullName
            })
        }
        $totalBytes = 0L
        foreach ($rec in $records) {
            $totalBytes += [long]$rec.length
        }
        $manifest = [ordered]@{
            schemaVersion = 1
            kind = 'mypowertools-ota-file-manifest'
            product = 'MyPowerTools'
            version = $Version
            generatedAtUtc = [DateTimeOffset]::UtcNow.ToString('O')
            fileCount = $records.Count
            totalBytes = $totalBytes
            files = $records.ToArray()
        }
        Write-Utf8NoBomNew -Path $manifestPath -Content ($manifest | ConvertTo-Json -Depth 6)
        $manifestSha256 = Get-Sha256Lower -Path $manifestPath
    }

    $zipPath = ''
    $zipSha256 = ''
    $zipSize = 0L
    $feedPath = ''
    if ($CreateZip) {
        $zipPath = $plannedZipPath
        Write-ZipFromDirectoryNoReparse -SourceDir $stageTemp -ZipPath $zipPath
        $createdSiblingFiles.Add($zipPath)
        $zipItem = Get-Item -LiteralPath $zipPath -Force
        $zipSize = [long]$zipItem.Length
        $zipSha256 = Get-Sha256Lower -Path $zipPath
        Write-Utf8NoBomNew -Path $plannedZipShaPath -Content "$zipSha256  $zipAssetName`n"
        $createdSiblingFiles.Add($plannedZipShaPath)

        if (-not $SkipManifest) {
            Copy-FileNoOverwrite -SourcePath $manifestPath -DestinationPath $plannedExternalManifestPath
            $createdSiblingFiles.Add($plannedExternalManifestPath)
            $manifestSha256 = Get-Sha256Lower -Path $plannedExternalManifestPath
        }

        if ($AllowUnsigned -and -not $SkipManifest) {
            $feedPath = $plannedFeedPath
            $feed = [ordered]@{
                schemaVersion = 1
                kind = 'mypowertools-ota-channel-feed'
                product = 'MyPowerTools'
                channel = $Channel
                version = $Version
                publishedAtUtc = [DateTimeOffset]::UtcNow.ToString('O')
                full = [ordered]@{
                    asset = $zipAssetName
                    sha256 = $zipSha256
                    size = $zipSize
                    manifestAsset = $manifestAssetName
                    manifestSha256 = $manifestSha256
                }
                deltas = @()
                signing = [ordered]@{
                    algorithm = 'ed25519'
                    signed = $false
                    publicKeyHex = ''
                    signatureAsset = ''
                }
            }
            Write-Utf8NoBomNew -Path $feedPath -Content ($feed | ConvertTo-Json -Depth 6)
            $createdSiblingFiles.Add($feedPath)
        }
    }

    if ($outputIsExistingEmptyDir) {
        if (Test-IsReparsePoint -Path $outputDirFull) {
            throw "Refusing to replace reparse point OutputDir: $outputDirFull"
        }
        [IO.Directory]::Delete($outputDirFull, $false)
        $deletedEmptyOutputDir = $true
    }
    [IO.Directory]::Move($stageTemp, $outputDirFull)
    $stageTempMoved = $true

    $succeeded = $true
    $outputSummary = [ordered]@{
        success = $true
        outputDir = $outputDirFull
        version = $Version
        channel = $Channel
        runtime = 'rust-native'
        dotnetRequired = $false
        executableCount = $exeEntries.Count
        requiredExecutableCount = $requiredExecutables.Count
        optionalExecutablesStaged = $stagedOptionalExecutables.ToArray()
        maintenancePackageStaged = $hasMaintenancePackage
        manifestSha256 = $manifestSha256
        zipPath = $zipPath
        zipSha256 = $zipSha256
        zipSize = $zipSize
        unsignedFeedPath = $feedPath
    }
    if ($hasMaintenancePackage) {
        $outputSummary['maintenancePackageAsset'] = $maintenanceAssetName
        $outputSummary['maintenancePackageLength'] = [long]$stagedMaintenanceInfo.packageLength
        $outputSummary['maintenancePackageSha256'] = $stagedMaintenancePkgSha
    }
    $outputSummary | ConvertTo-Json -Depth 5
}
catch {
    for ($i = $createdSiblingFiles.Count - 1; $i -ge 0; $i--) {
        $createdPath = $createdSiblingFiles[$i]
        if ((Test-EntryExistsNoFollow -Path $createdPath) -and -not (Test-IsReparsePoint -Path $createdPath) -and [IO.File]::Exists($createdPath)) {
            try { [IO.File]::Delete($createdPath) } catch { }
        }
    }
    if ($deletedEmptyOutputDir -and -not (Test-EntryExistsNoFollow -Path $outputDirFull)) {
        try { [IO.Directory]::CreateDirectory($outputDirFull) | Out-Null } catch { }
    }
    throw
}
finally {
    if ($stageTempCreated -and -not $stageTempMoved) {
        try {
            Remove-OwnedStageTempDir -StageDir $stageTemp -ExpectedParent $outputParentCanonical
        }
        catch {
            if ($succeeded) {
                throw
            }
            Write-Warning "Failed to clean up staging temp directory '$stageTemp': $($_.Exception.Message)"
        }
    }
}
