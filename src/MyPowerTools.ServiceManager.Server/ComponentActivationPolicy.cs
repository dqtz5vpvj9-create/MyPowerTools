using System.Text.Json;

namespace MyPowerTools.ServiceManager.Server;

/// <summary>Consult persisted switches at activation boundaries, without opening a plugin or polling.</summary>
public sealed class ComponentActivationPolicy(string modulesRoot, string stateRoot)
{
    private readonly string _state = Path.Combine(stateRoot, "modules.enabled.json");

    public bool Allows(string toolId)
    {
        if (!File.Exists(_state) || !Directory.Exists(modulesRoot)) return true;
        try
        {
            // A suite can contain several tools. Never infer ownership from its package name.
            var owner = ResolveOwner(toolId);
            if (owner is null) return true; // Standalone units such as the Runner have no tool.
            using var state = JsonDocument.Parse(File.ReadAllText(_state));
            var root = state.RootElement;
            bool Contains(string key) => root.TryGetProperty(key, out var values) &&
                values.ValueKind == JsonValueKind.Array &&
                values.EnumerateArray().Any(id => string.Equals(id.GetString(), owner, StringComparison.OrdinalIgnoreCase));
            return !Contains("DisabledModules") &&
                (!root.TryGetProperty("DefaultMode", out var mode) ||
                 !string.Equals(mode.GetString(), "allowlist", StringComparison.OrdinalIgnoreCase) ||
                 Contains("EnabledModules"));
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException or InvalidOperationException)
        {
            Console.Error.WriteLine($"Cannot determine activation state of {toolId}: {error.Message}");
            return false;
        }
    }

    private string? ResolveOwner(string toolId)
    {
        foreach (var package in Directory.EnumerateDirectories(modulesRoot))
        {
            var direct = ReadOwner(package, toolId);
            if (direct is not null) return direct;
            var children = Path.Combine(package, "modules");
            if (!Directory.Exists(children)) continue;
            foreach (var child in Directory.EnumerateDirectories(children))
            {
                var nested = ReadOwner(child, toolId);
                if (nested is not null) return nested;
            }
        }
        return null;
    }

    private static string? ReadOwner(string directory, string toolId)
    {
        var path = Path.Combine(directory, "ui", "tool.json");
        if (!File.Exists(path)) return null;
        try
        {
            using var tool = JsonDocument.Parse(File.ReadAllText(path));
            var root = tool.RootElement;
            return root.TryGetProperty("toolId", out var id) &&
                   string.Equals(id.GetString(), toolId, StringComparison.OrdinalIgnoreCase) &&
                   root.TryGetProperty("ownerModuleId", out var owner) ? owner.GetString() : null;
        }
        catch (JsonException) { return null; } // An unrelated damaged manifest must not block other tools.
    }
}
