using System.Collections.Concurrent;
using System.Text.Json;
using System.Text.Json.Nodes;
using MyPowerTools.Abstractions;
using MyPowerTools.Platform.Abstractions;

namespace MyPowerTools.ServiceManager.Server;

/// <summary>
/// Loads and tracks Service Unit manifests from a deploy root.
/// The deploy root is versioned and separate from source <c>bin/Debug</c>; ordinary
/// Shell/Runner builds never touch activated units here.
///
/// Manifest layout (one JSON file per unit under <c>&lt;deployRoot&gt;/units/&lt;id&gt;.json</c>):
/// <code>
/// {
///   "id": "screenease.service",
///   "toolId": "screenease",
///   "displayName": "ScreenEase Service",
///   "exec": "ScreenEase.Service.exe",
///   "arguments": ["--pipe-only"],
///   "workingDirectory": "",
///   "environment": { "ScreenEase__Transport": "pipe" },
///   "autostart": true,
///   "restartPolicy": { "maxRestarts": 3, "backoffMs": 2000 },
///   "readiness": { "kind": "pipe", "address": "screenease.core", "timeoutMs": 5000 },
///   "stopTimeoutMs": 5000,
///   "dataRoots": ["%LOCALAPPDATA%/ScreenEase"],
///   "dependsOn": [],
///   "instanceToken": "..."
/// }
/// </code>
/// </summary>
public sealed class ServiceUnitCatalog
{
    private static readonly JsonSerializerOptions WriteJsonOptions = new() { WriteIndented = true };

    private readonly string _deployRoot;
    private readonly string _unitsDirectory;
    private readonly string? _payloadRoot;
    private readonly string? _dataRoot;
    private readonly string? _installRoot;
    private readonly ConcurrentDictionary<string, ServiceUnitManifest> _manifests = new(StringComparer.OrdinalIgnoreCase);

    public ServiceUnitCatalog(string deployRoot)
        : this(deployRoot, payloadRoot: null, dataRoot: null, installRoot: null)
    {
    }

    public ServiceUnitCatalog(
        string deployRoot,
        string? payloadRoot,
        string? dataRoot,
        string? installRoot)
    {
        _deployRoot = deployRoot;
        _unitsDirectory = Path.Combine(deployRoot, "units");
        _payloadRoot = string.IsNullOrWhiteSpace(payloadRoot) ? null : Path.GetFullPath(payloadRoot);
        _dataRoot = string.IsNullOrWhiteSpace(dataRoot) ? null : Path.GetFullPath(dataRoot);
        _installRoot = string.IsNullOrWhiteSpace(installRoot) ? null : Path.GetFullPath(installRoot);
    }

    public string DeployRoot => _deployRoot;

    public IReadOnlyCollection<ServiceUnitManifest> Manifests => _manifests.Values.ToArray();

    /// <summary>
    /// Materializes or refreshes shipped unit templates from <c>{installRoot}/service-units/*/unit-manifest.json</c>
    /// atomically into <c>{deployRoot}/units/{id}.json</c>. Custom units already present in
    /// <c>{deployRoot}/units</c> (such as <c>mpt-runner.service.json</c>) are preserved untouched.
    /// </summary>
    public int SyncFromPayload()
    {
        if (string.IsNullOrWhiteSpace(_payloadRoot) || !Directory.Exists(_payloadRoot))
        {
            return 0;
        }

        var effectiveInstallRoot = _installRoot
            ?? Directory.GetParent(_payloadRoot)?.FullName
            ?? _payloadRoot;
        var effectiveDataRoot = _dataRoot
            ?? Directory.GetParent(_deployRoot)?.FullName
            ?? _deployRoot;
        var resolvedDotnetRoot = DotNetRuntimeEnvironment.ResolveEffectiveRoot(effectiveInstallRoot)
            ?? Environment.GetEnvironmentVariable("DOTNET_ROOT");

        Directory.CreateDirectory(_unitsDirectory);
        var syncedCount = 0;

        foreach (var unitDirectory in Directory.EnumerateDirectories(_payloadRoot).OrderBy(static p => p, StringComparer.OrdinalIgnoreCase))
        {
            var templatePath = Path.Combine(unitDirectory, "unit-manifest.json");
            if (!File.Exists(templatePath))
            {
                continue;
            }

            try
            {
                var node = JsonNode.Parse(File.ReadAllText(templatePath)) as JsonObject;
                if (node is null)
                {
                    continue;
                }

                var unitId = node["id"]?.GetValue<string>()?.Trim();
                var dirName = Path.GetFileName(unitDirectory);
                if (string.IsNullOrWhiteSpace(unitId) ||
                    !string.Equals(unitId, dirName, StringComparison.OrdinalIgnoreCase))
                {
                    Console.Error.WriteLine(
                        $"[ServiceManager] skipping payload unit '{templatePath}': id '{unitId}' does not match directory '{dirName}'.");
                    continue;
                }

                var rawExec = node["exec"]?.GetValue<string>()?.Trim() ?? "";
                if (string.IsNullOrWhiteSpace(rawExec))
                {
                    continue;
                }

                var binRoot = Path.GetFullPath(Path.Combine(unitDirectory, "bin"));
                var execFileName = Path.GetFileName(rawExec);
                var resolvedExec = Path.GetFullPath(Path.Combine(binRoot, execFileName));
                if (!File.Exists(resolvedExec))
                {
                    var fallbackExec = Path.GetFullPath(Path.Combine(unitDirectory, rawExec));
                    if (File.Exists(fallbackExec))
                    {
                        resolvedExec = fallbackExec;
                        binRoot = Path.GetDirectoryName(fallbackExec) ?? unitDirectory;
                    }
                    else
                    {
                        Console.Error.WriteLine(
                            $"[ServiceManager] skipping payload unit '{unitId}': executable not found at '{resolvedExec}'.");
                        continue;
                    }
                }

                var toolId = node["toolId"]?.GetValue<string>()?.Trim() ?? "";
                var toolDataRoot = string.IsNullOrWhiteSpace(toolId)
                    ? Path.Combine(effectiveDataRoot, "state", "tools", unitId)
                    : Path.Combine(effectiveDataRoot, "state", "tools", toolId);

                node["exec"] = resolvedExec;
                node["workingDirectory"] = binRoot;

                var envNode = new JsonObject();
                if (node["environment"] is JsonObject existingEnv)
                {
                    foreach (var kvp in existingEnv)
                    {
                        if (kvp.Value is JsonValue val && val.TryGetValue<string>(out var s))
                        {
                            envNode[kvp.Key] = Expand(s);
                        }
                    }
                }

                envNode["MPT_DATA_ROOT"] = effectiveDataRoot;
                envNode["MPT_TOOL_DATA_ROOT"] = toolDataRoot;
                envNode["MPT_INSTALL_ROOT"] = effectiveInstallRoot;
                if (!string.IsNullOrWhiteSpace(resolvedDotnetRoot))
                {
                    envNode["DOTNET_ROOT"] = resolvedDotnetRoot;
                }

                node["environment"] = envNode;

                var dataRoots = new JsonArray();
                var seenRoots = new HashSet<string>(OperatingSystem.IsWindows() ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal);
                if (node["dataRoots"] is JsonArray existingDataRoots)
                {
                    foreach (var item in existingDataRoots)
                    {
                        if (item is JsonValue val && val.TryGetValue<string>(out var rawRoot) && !string.IsNullOrWhiteSpace(rawRoot))
                        {
                            var expandedRoot = Expand(rawRoot);
                            if (seenRoots.Add(expandedRoot))
                            {
                                dataRoots.Add(JsonValue.Create(expandedRoot));
                            }
                        }
                    }
                }

                if (seenRoots.Add(toolDataRoot))
                {
                    dataRoots.Add(JsonValue.Create(toolDataRoot));
                }

                node["dataRoots"] = dataRoots;

                if (node["arguments"] is JsonArray argsArray)
                {
                    for (var i = 0; i < argsArray.Count; i++)
                    {
                        if (argsArray[i] is JsonValue argVal &&
                            argVal.TryGetValue<string>(out var argStr) &&
                            string.Equals(argStr, "--heartbeat-file", StringComparison.Ordinal) &&
                            i + 1 < argsArray.Count)
                        {
                            argsArray[i + 1] = Path.Combine(effectiveDataRoot, "state", $"{unitId}.heartbeat");
                            i++;
                        }
                    }
                }

                var serialized = node.ToJsonString(WriteJsonOptions);
                var targetPath = Path.Combine(_unitsDirectory, $"{unitId}.json");
                if (File.Exists(targetPath))
                {
                    try
                    {
                        var existingText = File.ReadAllText(targetPath);
                        if (string.Equals(existingText, serialized, StringComparison.Ordinal))
                        {
                            syncedCount++;
                            continue;
                        }
                    }
                    catch
                    {
                        // Rewrite unreadable/corrupt manifest atomically below.
                    }
                }

                WriteFileAtomically(targetPath, serialized);
                syncedCount++;
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"[ServiceManager] failed to sync payload unit '{templatePath}': {ex.Message}");
            }
        }

        return syncedCount;
    }

    private static void WriteFileAtomically(string targetPath, string content)
    {
        var directory = Path.GetDirectoryName(targetPath)!;
        Directory.CreateDirectory(directory);
        var tempPath = Path.Combine(directory, $"{Path.GetFileName(targetPath)}.{Guid.NewGuid():N}.tmp");
        try
        {
            File.WriteAllText(tempPath, content, new System.Text.UTF8Encoding(encoderShouldEmitUTF8Identifier: false));
            File.Move(tempPath, targetPath, overwrite: true);
        }
        finally
        {
            if (File.Exists(tempPath))
            {
                try { File.Delete(tempPath); } catch { }
            }
        }
    }

    /// <summary>
    /// Reloads manifests from disk, returning the count loaded.
    ///
    /// A unit disappears from the catalog only when its file is gone. A file that is present but
    /// unreadable keeps its previously loaded definition, because manifests are rewritten in place
    /// and a reload can catch one half-written — and to the engine "absent from the reloaded set"
    /// means "uninstalled", which force-stops a perfectly healthy unit.
    /// </summary>
    public int Reload()
    {
        SyncFromPayload();

        if (!Directory.Exists(_unitsDirectory))
        {
            _manifests.Clear();
            return 0;
        }

        var loaded = new Dictionary<string, ServiceUnitManifest>(StringComparer.OrdinalIgnoreCase);
        foreach (var file in Directory.EnumerateFiles(_unitsDirectory, "*.json"))
        {
            ServiceUnitManifest? manifest = null;
            try
            {
                manifest = ParseManifest(File.ReadAllText(file), Path.GetDirectoryName(file));
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine($"[ServiceManager] unit manifest '{file}' could not be read: {ex.Message}");
            }

            if (manifest is not null)
            {
                loaded[manifest.Id] = manifest;
            }
            else if (_manifests.TryGetValue(Path.GetFileNameWithoutExtension(file), out var previous))
            {
                Console.Error.WriteLine(
                    $"[ServiceManager] unit manifest '{file}' is unusable; keeping the last good definition for '{previous.Id}'.");
                loaded[previous.Id] = previous;
            }
        }

        foreach (var removedId in _manifests.Keys.Where(id => !loaded.ContainsKey(id)).ToArray())
        {
            _manifests.TryRemove(removedId, out _);
        }

        foreach (var (id, manifest) in loaded)
        {
            _manifests[id] = manifest;
        }

        return _manifests.Count;
    }

    public ServiceUnitManifest? TryGet(string unitId)
        => _manifests.TryGetValue(unitId, out var manifest) ? manifest : null;

    private static ServiceUnitManifest? ParseManifest(string json, string? manifestDirectory)
    {
        using var doc = JsonDocument.Parse(json);
        var root = doc.RootElement;
        if (!root.TryGetProperty("id", out var idEl) || idEl.GetString() is not { } id)
        {
            return null;
        }

        var toolId = root.TryGetProperty("toolId", out var t) ? t.GetString() ?? "" : "";
        var displayName = root.TryGetProperty("displayName", out var dn) ? dn.GetString() ?? id : id;
        var execRaw = root.TryGetProperty("exec", out var e) ? e.GetString() ?? "" : "";
        var exec = ResolvePath(execRaw, manifestDirectory);

        var arguments = new List<string>();
        if (root.TryGetProperty("arguments", out var argsEl) && argsEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var item in argsEl.EnumerateArray())
            {
                if (item.ValueKind == JsonValueKind.String && item.GetString() is { } a)
                {
                    arguments.Add(Expand(a));
                }
            }
        }

        var workingDirectory = root.TryGetProperty("workingDirectory", out var wd) ? ResolvePath(wd.GetString() ?? "", manifestDirectory) : null;

        var environment = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        if (root.TryGetProperty("environment", out var envEl) && envEl.ValueKind == JsonValueKind.Object)
        {
            foreach (var prop in envEl.EnumerateObject())
            {
                environment[prop.Name] = Expand(prop.Value.GetString() ?? "");
            }
        }

        var autostart = root.TryGetProperty("autostart", out var au) && au.GetBoolean();
        var stopTimeoutMs = root.TryGetProperty("stopTimeoutMs", out var st) ? st.GetInt32() : 5000;

        ServiceUnitRestartPolicy? restartPolicy = null;
        if (root.TryGetProperty("restartPolicy", out var rpEl) && rpEl.ValueKind == JsonValueKind.Object)
        {
            var max = rpEl.TryGetProperty("maxRestarts", out var mr) ? mr.GetInt32() : 3;
            var backoffMs = rpEl.TryGetProperty("backoffMs", out var bf) ? bf.GetInt32() : 2000;
            restartPolicy = new ServiceUnitRestartPolicy(max, TimeSpan.FromMilliseconds(backoffMs));
        }

        ServiceUnitReadiness? readiness = null;
        if (root.TryGetProperty("readiness", out var rdEl) && rdEl.ValueKind == JsonValueKind.Object)
        {
            var kind = rdEl.TryGetProperty("kind", out var k) ? k.GetString() ?? "none" : "none";
            var address = rdEl.TryGetProperty("address", out var ad)
                ? Expand(ad.GetString() ?? "")
                : null;
            var timeoutMs = rdEl.TryGetProperty("timeoutMs", out var to) ? to.GetInt32() : 5000;
            readiness = new ServiceUnitReadiness(kind, address, TimeSpan.FromMilliseconds(timeoutMs));
        }

        var dataRoots = new List<string>();
        if (root.TryGetProperty("dataRoots", out var drEl) && drEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var item in drEl.EnumerateArray())
            {
                if (item.ValueKind == JsonValueKind.String && item.GetString() is { } d)
                {
                    dataRoots.Add(Expand(d));
                }
            }
        }

        var dependsOn = new List<string>();
        if (root.TryGetProperty("dependsOn", out var depEl) && depEl.ValueKind == JsonValueKind.Array)
        {
            foreach (var item in depEl.EnumerateArray())
            {
                if (item.ValueKind == JsonValueKind.String && item.GetString() is { } dp)
                {
                    dependsOn.Add(dp);
                }
            }
        }

        var instanceToken = root.TryGetProperty("instanceToken", out var it) ? it.GetString() ?? "" : "";

        return new ServiceUnitManifest(
            Id: id,
            ToolId: toolId,
            DisplayName: displayName,
            Exec: exec,
            Arguments: arguments,
            WorkingDirectory: string.IsNullOrWhiteSpace(workingDirectory) ? null : workingDirectory,
            Environment: environment,
            Autostart: autostart,
            RestartPolicy: restartPolicy,
            Readiness: readiness,
            StopTimeout: TimeSpan.FromMilliseconds(stopTimeoutMs),
            DataRoots: dataRoots,
            DependsOn: dependsOn,
            InstanceToken: instanceToken);
    }

    private static string ResolvePath(string path, string? relativeTo)
    {
        path = Expand(path);
        if (string.IsNullOrWhiteSpace(path))
        {
            return path;
        }

        if (Path.IsPathRooted(path))
        {
            return path;
        }

        return string.IsNullOrEmpty(relativeTo) ? path : Path.GetFullPath(Path.Combine(relativeTo, path));
    }

    private static string Expand(string path)
    {
        if (string.IsNullOrEmpty(path))
        {
            return path;
        }

        var expanded = Environment.ExpandEnvironmentVariables(path);
        var temporaryRoot = Path.GetTempPath().TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        var userRoot = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile)
            .TrimEnd(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        expanded = expanded
            .Replace("$TMPDIR", temporaryRoot, StringComparison.Ordinal)
            .Replace("${TMPDIR}", temporaryRoot, StringComparison.Ordinal)
            .Replace("$HOME", userRoot, StringComparison.Ordinal)
            .Replace("${HOME}", userRoot, StringComparison.Ordinal);
        if (expanded == "~")
        {
            return Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        }

        if (expanded.StartsWith("~/", StringComparison.Ordinal) ||
            expanded.StartsWith("~\\", StringComparison.Ordinal))
        {
            return NormalizeSeparators(Path.Combine(
                Environment.GetFolderPath(Environment.SpecialFolder.UserProfile),
                expanded[2..]));
        }

        return NormalizeSeparators(expanded);
    }

    /// <summary>
    /// Rewrites the POSIX separators left behind when expansion roots a path on this machine.
    /// </summary>
    /// <remarks>
    /// A manifest that reads "$TMPDIR/mypowertools/remote-notifications.core.sock" expands on
    /// Windows to a Windows temporary root followed by POSIX separators, so the result is a mixed
    /// "C:\Users\...\Temp/mypowertools/..." that compares unequal to every path this process
    /// builds for the same file. Windows accepts '/' when opening it, which is why the damage
    /// shows up in comparisons rather than as a missing file.
    ///
    /// Only a path that expansion has actually rooted here can be in that state. A manifest
    /// carrying an absolute POSIX path already - a macOS unit being read on Windows - is not ours
    /// to rewrite and comes back verbatim. On Unix '\' is a legal character in a file name, so
    /// nothing is rewritten there at all.
    /// </remarks>
    private static string NormalizeSeparators(string path)
    {
        if (!OperatingSystem.IsWindows() || string.IsNullOrEmpty(path))
        {
            return path;
        }

        var rootedHere = (path.Length >= 2 && path[1] == ':') ||
                         path.StartsWith(@"\\", StringComparison.Ordinal);
        return rootedHere ? path.Replace('/', Path.DirectorySeparatorChar) : path;
    }
}
